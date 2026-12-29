//! A bucket that behaves like S3 where a local one doesn't: it can refuse a
//! delete or a write, and it has no native transactions.

use gitquarry_core::app::AppContext;
use gitquarry_core::storage::{Backend, Cas};
use s3db::{CacheConfig, CachedBackend, DeleteOutcome};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The bucket it wraps, except that a key starting with the given prefix is
/// never deleted: the delete answers as the S3 driver does when the bucket
/// refuses one, `Ok` with nothing confirmed. `as_atomic` stays at its
/// default, so `s3db::txn::run` takes the path it takes on S3.
#[derive(Debug)]
pub struct Undeletable {
    inner: Arc<dyn Backend>,
    prefix: String,
    /// A conditional write under this prefix always loses its race.
    contested: Option<String>,
    /// A conditional write under this prefix fails while the flag is up.
    failing: Option<(String, Arc<AtomicBool>)>,
    /// A conditional write under this prefix is stored and its answer lost.
    unanswered: Option<String>,
}

impl Undeletable {
    pub fn over(inner: Arc<dyn Backend>, prefix: &str) -> Arc<dyn Backend> {
        Arc::new(Undeletable {
            inner,
            prefix: prefix.to_string(),
            contested: None,
            failing: None,
            unanswered: None,
        })
    }

    /// The bucket it wraps, except that every write under `prefix` answers
    /// as one that another writer got to first.
    pub fn contested(inner: Arc<dyn Backend>, prefix: &str) -> Arc<dyn Backend> {
        Arc::new(Undeletable {
            inner,
            prefix: "no key starts like this".to_string(),
            contested: Some(prefix.to_string()),
            failing: None,
            unanswered: None,
        })
    }

    /// The bucket it wraps, except that every write under `prefix` fails.
    pub fn failing(inner: Arc<dyn Backend>, prefix: &str) -> Arc<dyn Backend> {
        Self::failing_while(inner, prefix, Arc::new(AtomicBool::new(true)))
    }

    /// [`Self::failing`], only while `down` is set.
    pub fn failing_while(inner: Arc<dyn Backend>, prefix: &str, down: Arc<AtomicBool>) -> Arc<dyn Backend> {
        Arc::new(Undeletable {
            inner,
            prefix: "no key starts like this".to_string(),
            contested: None,
            failing: Some((prefix.to_string(), down)),
            unanswered: None,
        })
    }

    /// The bucket it wraps, except that every write under `prefix` is stored
    /// and then reported as failed, as when the connection drops before the
    /// answer.
    pub fn unanswered(inner: Arc<dyn Backend>, prefix: &str) -> Arc<dyn Backend> {
        Arc::new(Undeletable {
            inner,
            prefix: "no key starts like this".to_string(),
            contested: None,
            failing: None,
            unanswered: Some(prefix.to_string()),
        })
    }

    fn refuses(&self, key: &str) -> bool {
        key.starts_with(&self.prefix)
    }
}

/// `ctx` over the same bucket, which now refuses to delete under `prefix`,
/// behind the read cache a server has.
pub fn refusing_deletes(ctx: AppContext, prefix: &str) -> AppContext {
    let bucket = Undeletable::over(Arc::clone(&ctx.backend), prefix);
    AppContext {
        backend: Arc::new(CachedBackend::new(bucket, CacheConfig::default())),
        ..ctx
    }
}

/// `ctx` over the same bucket without its native transactions.
pub fn without_transactions(ctx: AppContext) -> AppContext {
    AppContext {
        backend: Undeletable::over(Arc::clone(&ctx.backend), "no key starts like this"),
        ..ctx
    }
}

#[async_trait::async_trait]
impl Backend for Undeletable {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        if self.contested.as_ref().is_some_and(|prefix| key.starts_with(prefix)) {
            return Ok(Cas::Conflict);
        }
        if let Some((prefix, down)) = &self.failing
            && key.starts_with(prefix)
            && down.load(Ordering::SeqCst)
        {
            anyhow::bail!("write of {key} refused");
        }
        let written = self.inner.put_cas(key, body, expected_etag).await;
        if self.unanswered.as_ref().is_some_and(|prefix| key.starts_with(prefix)) {
            anyhow::bail!("no answer to the write of {key}: {written:?}");
        }
        written
    }

    async fn delete(&self, key: &str) -> anyhow::Result<DeleteOutcome> {
        if self.refuses(key) {
            return Ok(DeleteOutcome::new(1, 0));
        }
        self.inner.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        if self.refuses(key) {
            anyhow::bail!("delete of {key} refused");
        }
        self.inner.delete_cas(key, expected_etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<DeleteOutcome> {
        let allowed: Vec<String> = keys.iter().filter(|key| !self.refuses(key)).cloned().collect();
        let outcome = self.inner.delete_many(&allowed).await?;
        Ok(DeleteOutcome::new(keys.len(), outcome.confirmed))
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
