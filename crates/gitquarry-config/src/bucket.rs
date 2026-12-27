//! The bucket named in a config, with a bound on how long one call to a remote
//! one may take.
//!
//! The S3 client `s3db` builds bounds connecting and, through the SDK's
//! stalled-stream protection, a body that stops moving. Neither covers the
//! wait between a request sent and the first byte of its answer: an endpoint
//! that takes the request and never replies holds the caller forever, and
//! with it the caller's locks and every later pass of a periodic sweep.

use crate::driver::build_driver;
use anyhow::{Context, Result, bail};
use s3db::{AtomicBackend, Backend, BackendConfig, Cas, DeleteOutcome, ListPage, RangeBackend};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// One request over one object held in memory, or one page of a listing.
const CALL_LIMIT: Duration = Duration::from_secs(120);
/// A call that is many requests underneath: a whole-prefix listing pages
/// through the bucket, a bulk delete goes a thousand keys at a time.
const BULK_LIMIT: Duration = Duration::from_secs(30 * 60);
/// The slowest upload given time to finish, in bytes per second; the same
/// rate a release asset sent to a forge is held to.
const MIN_UPLOAD_RATE: u64 = 256 * 1024;
/// How long a download may go without its file growing.
const DOWNLOAD_STALL: Duration = Duration::from_secs(120);

/// Fails a call to `inner` that outlives its bound with an ordinary,
/// retryable error. A write cut this way may still have landed, the same
/// ambiguity as a dropped connection, which core's retry and spool layers above
/// settle by reading the key back and a module's caller has to retry.
#[derive(Debug)]
struct DeadlineBackend {
    inner: Arc<dyn Backend>,
}

/// The driver of `cfg`, where a call that a remote bucket doesn't answer fails
/// instead of waiting for good. An upload is given the time its size needs, and
/// a download goes on for as long as it keeps moving. Every binary opens its
/// bucket here: s3db's own `build_backend` only bounds connecting, and its
/// [`Backend::delete_cas`] fails on MinIO and R2.
///
/// A local driver answers `as_any` as the `s3db` type it is, to be told apart
/// by it, and has no deadline: a local disk has no peer that can go silent.
///
/// # Errors
///
/// What `cfg` says can't be a bucket, such as a malformed endpoint. Nothing is
/// asked of the bucket yet.
pub fn open_bucket(cfg: &BackendConfig) -> Result<Arc<dyn Backend>> {
    let driver = build_driver(cfg)?;
    Ok(match cfg {
        BackendConfig::Local(_) => driver,
        _ => Arc::new(DeadlineBackend { inner: driver }),
    })
}

async fn within<T>(limit: Duration, what: &str, key: &str, call: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(limit, call)
        .await
        .with_context(|| format!("{what} {key}: the bucket didn't answer within {} s", limit.as_secs()))?
}

/// Resolves once `dest` hasn't grown for [`DOWNLOAD_STALL`]. A missing file
/// counts as empty: the driver creates it only when the answer starts.
async fn stalled(dest: &Path) {
    let mut seen = 0;
    loop {
        tokio::time::sleep(DOWNLOAD_STALL).await;
        let len = tokio::fs::metadata(dest).await.map_or(0, |meta| meta.len());
        if len == seen {
            return;
        }
        seen = len;
    }
}

#[async_trait::async_trait]
impl Backend for DeadlineBackend {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_atomic(&self) -> Option<&dyn AtomicBackend> {
        self.inner.as_atomic()
    }

    fn as_range(&self) -> Option<&dyn RangeBackend> {
        self.inner.as_range()
    }

    fn as_spool(&self) -> Option<&s3db::SpooledBackend> {
        self.inner.as_spool()
    }

    fn evict(&self, key: &str) {
        self.inner.evict(key);
    }

    async fn get_uncached(&self, key: &str) -> Result<(Vec<u8>, Option<String>)> {
        within(CALL_LIMIT, "reading", key, self.inner.get_uncached(key)).await
    }

    async fn get(&self, key: &str) -> Result<(Vec<u8>, Option<String>)> {
        within(CALL_LIMIT, "reading", key, self.inner.get(key)).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        within(CALL_LIMIT, "reading", key, self.inner.get_range(key, offset, len)).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> Result<Cas> {
        within(CALL_LIMIT, "writing", key, self.inner.put_cas(key, body, expected_etag)).await
    }

    async fn delete(&self, key: &str) -> Result<DeleteOutcome> {
        within(CALL_LIMIT, "deleting", key, self.inner.delete(key)).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> Result<Cas> {
        within(CALL_LIMIT, "deleting", key, self.inner.delete_cas(key, expected_etag)).await
    }

    async fn delete_many(&self, keys: &[String]) -> Result<DeleteOutcome> {
        let first = keys.first().map_or("", String::as_str);
        within(BULK_LIMIT, "deleting a batch from", first, self.inner.delete_many(keys)).await
    }

    async fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        within(BULK_LIMIT, "listing", prefix, self.inner.list_prefix(prefix)).await
    }

    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<ListPage> {
        within(
            CALL_LIMIT,
            "listing",
            prefix,
            self.inner.list_page(prefix, after, limit),
        )
        .await
    }

    async fn hides_nested_keys(&self) -> Result<bool> {
        let probe = self.inner.hides_nested_keys();
        within(CALL_LIMIT, "looking into how it lists", "nested keys", probe).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> Result<()> {
        let size = tokio::fs::metadata(source)
            .await
            .with_context(|| format!("checking size of {}", source.display()))?
            .len();
        let limit = CALL_LIMIT + Duration::from_secs(size / MIN_UPLOAD_RATE);
        within(limit, "uploading", key, self.inner.put_stream(key, source)).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> Result<()> {
        tokio::select! {
            downloaded = self.inner.get_stream(key, dest) => downloaded,
            () = stalled(dest) => bail!("downloading {key}: nothing arrived for {} s", DOWNLOAD_STALL.as_secs()),
        }
    }
}
