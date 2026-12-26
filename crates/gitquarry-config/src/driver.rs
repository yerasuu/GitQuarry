//! The storage driver of a config's `s3db` backend, for every binary that
//! opens a bucket.

use crate::files_keys::CollapsedKeys;
use anyhow::{Context, Result, bail};
use s3db::backend::is_permanent;
use s3db::{AtomicBackend, Backend, BackendConfig, Cas, DeleteOutcome, ListPage, LocalEngine, RangeBackend};
use std::path::Path;
use std::sync::Arc;
use tokio::io::AsyncWrite;

/// Builds the driver `config` names, as `s3db::build_backend`, with
/// `allow_unconditional_delete` covering every conditional delete.
///
/// `s3db` applies that key to entries only and keeps refusing a direct
/// [`Backend::delete_cas`], which is how a claim, a package version or a group
/// is removed here: on an endpoint without conditional deletes those would
/// fail for good whatever the operator chose. An `s3`/`r2` driver is wrapped;
/// a `local` one still answers `as_any` as the `s3db` type it is.
///
/// # Errors
///
/// Parameters the driver can't be built with, such as a malformed endpoint.
pub(crate) fn build_driver(config: &BackendConfig) -> Result<Arc<dyn Backend>> {
    let driver = s3db::build_backend(config)?;
    let allow_unconditional_delete = match config {
        BackendConfig::S3(s3) => s3.allow_unconditional_delete,
        BackendConfig::R2(r2) => r2.allow_unconditional_delete,
        #[allow(deprecated)] // still what a directory without `engine` is on
        BackendConfig::Local(local) if local.engine == LocalEngine::Files => {
            return Ok(Arc::new(CollapsedKeys(driver)));
        }
        _ => return Ok(driver),
    };
    Ok(Arc::new(RemoteDriver {
        inner: driver,
        allow_unconditional_delete,
    }))
}

/// In the chain of an error of a conditional delete that the endpoint can't
/// make: nothing was deleted, and it goes on failing until an operator sets
/// `allow_unconditional_delete`. Look for it with `anyhow::Error::is`, to say so
/// to whoever asked for the delete.
#[derive(Debug)]
pub struct ConditionalDeleteRefused;

impl std::fmt::Display for ConditionalDeleteRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "conditional delete refused: for an endpoint without them (MinIO, R2), see \
             `allow_unconditional_delete` in docs/configuration.md",
        )
    }
}

#[derive(Debug)]
struct RemoteDriver {
    inner: Arc<dyn Backend>,
    allow_unconditional_delete: bool,
}

impl RemoteDriver {
    /// A write that lands between the read and the delete is deleted with the
    /// version that was asked for: what `allow_unconditional_delete` accepts.
    async fn delete_after_a_look(&self, key: &str, expected_etag: &str) -> Result<Cas> {
        let (_, etag) = self.inner.get_uncached(key).await?;
        if etag.as_deref() != Some(expected_etag) {
            return Ok(Cas::Conflict);
        }
        let outcome = self.inner.delete(key).await?;
        if outcome.confirmed < outcome.attempted {
            bail!("the bucket didn't confirm the delete of {key}");
        }
        Ok(Cas::Ok)
    }
}

#[async_trait::async_trait]
impl Backend for RemoteDriver {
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

    async fn get(&self, key: &str) -> Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }

    async fn get_uncached(&self, key: &str) -> Result<(Vec<u8>, Option<String>)> {
        self.inner.get_uncached(key).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> Result<Cas> {
        self.inner.put_cas(key, body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> Result<DeleteOutcome> {
        self.inner.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> Result<Cas> {
        match self.inner.delete_cas(key, expected_etag).await {
            Err(refused) if is_permanent(&refused) && self.allow_unconditional_delete => {
                self.delete_after_a_look(key, expected_etag).await
            }
            Err(refused) if is_permanent(&refused) => Err(refused).context(ConditionalDeleteRefused),
            deleted => deleted,
        }
    }

    async fn delete_many(&self, keys: &[String]) -> Result<DeleteOutcome> {
        self.inner.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }

    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<ListPage> {
        self.inner.list_page(prefix, after, limit).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> Result<()> {
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> Result<()> {
        self.inner.get_stream(key, dest).await
    }

    async fn get_stream_to(&self, key: &str, dest: &mut (dyn AsyncWrite + Send + Unpin)) -> Result<()> {
        self.inner.get_stream_to(key, dest).await
    }
}
