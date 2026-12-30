//! Reads past the backend's read cache, for a decision that can't be taken back.

use super::{Backend, Cas, is_stored};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use s3db::{AtomicBackend, DeleteOutcome, ListPage, RangeBackend, SpooledBackend};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::io::AsyncWrite;

/// A read-only view of a backend whose `get` answers with what the bucket holds now. The cache can
/// still have an object as it was before another process (a command, a hook, another instance) wrote it.
///
/// The etag of `get` only says that the object exists: no write can be conditioned on it.
#[derive(Debug)]
pub struct Uncached(pub Arc<dyn Backend>);

#[async_trait]
impl Backend for Uncached {
    async fn get(&self, key: &str) -> Result<(Vec<u8>, Option<String>)> {
        let body = tempfile::Builder::new()
            .prefix(".gitquarry-tmp-")
            .tempfile()
            .with_context(|| format!("creating a temp file for {key}"))?
            .into_temp_path();
        // The only read of a whole object that no cache answers.
        if self.0.get_stream(key, &body).await.is_err() {
            // It fails for a missing object too, without saying which it was.
            if !is_stored(self.0.as_ref(), key).await? {
                return Ok((Vec::new(), None));
            }
            // It may have been written since.
            self.0.get_stream(key, &body).await?;
        }
        let body = tokio::fs::read(&body)
            .await
            .with_context(|| format!("reading downloaded {key}"))?;
        Ok((body, Some("uncached".to_string())))
    }

    async fn put_cas(&self, key: &str, _body: Vec<u8>, _expected_etag: Option<&str>) -> Result<Cas> {
        bail!("read-only view of the bucket: {key} not written")
    }

    async fn delete(&self, key: &str) -> Result<DeleteOutcome> {
        bail!("read-only view of the bucket: {key} not deleted")
    }

    async fn delete_many(&self, keys: &[String]) -> Result<DeleteOutcome> {
        bail!("read-only view of the bucket: {} key(s) not deleted", keys.len())
    }

    async fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        self.0.list_prefix(prefix).await
    }

    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<ListPage> {
        self.0.list_page(prefix, after, limit).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.0.get_range(key, offset, len).await
    }

    async fn hides_nested_keys(&self) -> Result<bool> {
        self.0.hides_nested_keys().await
    }

    async fn put_stream(&self, key: &str, _source: &Path) -> Result<()> {
        bail!("read-only view of the bucket: {key} not written")
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> Result<()> {
        self.0.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A backend whose every `get` is answered by the bucket, with the object's own etag, and which the
/// caches below take in too. Unlike [`Uncached`] it writes, so a read and the write based on it can
/// both go through it. Meant to be used under a `RequestCache`
/// ([`crate::app::AppContext::latest_backend`]): by itself it downloads an object on every read.
#[derive(Debug)]
struct Latest {
    inner: Arc<dyn Backend>,
    /// Keys whose last write went through here and landed. A cache below downloads such an object
    /// again as part of the write, so what it has of it is no older than this backend's own reads,
    /// and a second download would tell nothing new.
    written: Mutex<HashSet<String>>,
    tally: Arc<Tally>,
}

/// What a [`latest_tallied`] backend has asked the bucket for.
#[derive(Debug, Default)]
pub(crate) struct Tally {
    found: AtomicUsize,
    missing: AtomicUsize,
    failed: AtomicBool,
}

impl Tally {
    /// How many objects were read, and how many reads found none.
    pub(crate) fn reads(&self) -> (usize, usize) {
        (self.found.load(Ordering::Relaxed), self.missing.load(Ordering::Relaxed))
    }

    /// Whether the bucket failed to answer a read since this was last asked.
    pub(crate) fn take_failed(&self) -> bool {
        self.failed.swap(false, Ordering::Relaxed)
    }

    fn note(&self, read: &Result<(Vec<u8>, Option<String>)>) {
        let Ok((_, etag)) = read else {
            self.failed.store(true, Ordering::Relaxed);
            return;
        };
        let count = if etag.is_some() { &self.found } else { &self.missing };
        count.fetch_add(1, Ordering::Relaxed);
    }
}

/// `backend` as the bucket has it: an object is downloaded the first time it is asked for here, then
/// remembered by what is returned alone. See [`crate::app::AppContext::latest_backend`].
pub(crate) fn latest(backend: Arc<dyn Backend>) -> Arc<dyn Backend> {
    latest_tallied(backend).0
}

/// [`latest`], with the count of what it reads.
pub(crate) fn latest_tallied(backend: Arc<dyn Backend>) -> (Arc<dyn Backend>, Arc<Tally>) {
    let latest = Latest::new(backend);
    let tally = Arc::clone(&latest.tally);
    (Arc::new(s3db::RequestCache::new(Arc::new(latest))), tally)
}

impl Latest {
    fn new(inner: Arc<dyn Backend>) -> Self {
        Latest {
            inner,
            written: Mutex::default(),
            tally: Arc::default(),
        }
    }

    fn written(&self) -> MutexGuard<'_, HashSet<String>> {
        self.written.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl Backend for Latest {
    async fn get(&self, key: &str) -> Result<(Vec<u8>, Option<String>)> {
        let is_own_write = self.written().contains(key);
        let read = match is_own_write {
            true => self.inner.get(key).await,
            false => self.inner.get_uncached(key).await,
        };
        self.tally.note(&read);
        read
    }

    async fn get_uncached(&self, key: &str) -> Result<(Vec<u8>, Option<String>)> {
        let read = self.inner.get_uncached(key).await;
        self.tally.note(&read);
        read
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> Result<Cas> {
        // Forgotten first: after a conflict, an error or a caller that stopped waiting, the bucket
        // may hold somebody else's.
        self.written().remove(key);
        let result = self.inner.put_cas(key, body, expected_etag).await;
        if matches!(result, Ok(Cas::Ok)) {
            self.written().insert(key.to_string());
        }
        result
    }

    async fn delete(&self, key: &str) -> Result<DeleteOutcome> {
        self.inner.delete(key).await
    }

    async fn delete_many(&self, keys: &[String]) -> Result<DeleteOutcome> {
        self.inner.delete_many(keys).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> Result<Cas> {
        self.inner.delete_cas(key, expected_etag).await
    }

    async fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }

    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<ListPage> {
        self.inner.list_page(prefix, after, limit).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }

    async fn hides_nested_keys(&self) -> Result<bool> {
        self.inner.hides_nested_keys().await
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

    fn evict(&self, key: &str) {
        self.inner.evict(key);
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_atomic(&self) -> Option<&dyn AtomicBackend> {
        self.inner.as_atomic()
    }

    fn as_range(&self) -> Option<&dyn RangeBackend> {
        self.inner.as_range()
    }

    fn as_spool(&self) -> Option<&SpooledBackend> {
        self.inner.as_spool()
    }
}
