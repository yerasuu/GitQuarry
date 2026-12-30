//! Asking a [`WriteGuard`] at the moment a change is written, for what doesn't
//! go through a [`crate::storage::remote::Remote`] that carries one.

use super::{AppContext, REQUEST_BACKEND};
use crate::storage::remote::{AccessLost, WriteGuard};
use crate::storage::{Backend, Cas};
use anyhow::Result;
use async_trait::async_trait;
use s3db::{AtomicBackend, BatchOp, BatchOutcome, DeleteOutcome, ListPage, RangeBackend, SpooledBackend};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::io::AsyncWrite;

impl AppContext {
    /// Runs `work`, whose first write is only made if `guard` lets it right
    /// before, and again if that write lost to another one. The ones that follow
    /// it go ahead: refused, they would leave the change half made. `None` is for
    /// whoever answers to nobody, such as the operator.
    ///
    /// Only what `work` writes through [`AppContext::backend`] is held, and only if
    /// it asks for that backend itself: one taken before, a
    /// [`crate::storage::remote::Remote`]'s included, writes unasked. So `work` is
    /// the change alone, without a confirmation or an audit entry before it.
    ///
    /// # Errors
    ///
    /// What `guard` refused with, whatever `work` made of it: nothing was written.
    /// A guard that couldn't tell fails that write of `work`'s instead.
    pub async fn while_allowed<T>(
        &self,
        guard: Option<&WriteGuard>,
        work: impl Future<Output = T>,
    ) -> Result<T, AccessLost> {
        let Some(guard) = guard else {
            return Ok(work.await);
        };
        let backend = Arc::new(GuardedWrites {
            inner: self.backend(),
            guard: guard.clone(),
            landed: AtomicBool::new(false),
            lost: OnceLock::new(),
        });
        let done = REQUEST_BACKEND
            .scope(Arc::clone(&backend) as Arc<dyn Backend>, work)
            .await;
        match backend.lost.get() {
            Some(lost) => Err(*lost),
            None => Ok(done),
        }
    }
}

#[derive(Debug)]
struct GuardedWrites {
    inner: Arc<dyn Backend>,
    guard: WriteGuard,
    landed: AtomicBool,
    lost: OnceLock<AccessLost>,
}

impl GuardedWrites {
    async fn allowed(&self) -> Result<()> {
        if self.landed.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(lost) = self.lost.get() {
            return Err((*lost).into());
        }
        // By the backend below: reading a session may write too, which would ask again.
        let checked = REQUEST_BACKEND.scope(Arc::clone(&self.inner), self.guard.check()).await;
        if let Some(lost) = checked.as_ref().err().and_then(AccessLost::of) {
            let _ = self.lost.set(lost);
        }
        checked
    }

    fn note<T>(&self, written: Result<T>, has_landed: impl FnOnce(&T) -> bool) -> Result<T> {
        if written.as_ref().is_ok_and(has_landed) {
            self.landed.store(true, Ordering::Release);
        }
        written
    }
}

#[async_trait]
impl Backend for GuardedWrites {
    async fn get(&self, key: &str) -> Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }

    async fn get_uncached(&self, key: &str) -> Result<(Vec<u8>, Option<String>)> {
        self.inner.get_uncached(key).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> Result<Cas> {
        self.allowed().await?;
        let written = self.inner.put_cas(key, body, expected_etag).await;
        self.note(written, |cas| *cas == Cas::Ok)
    }

    async fn delete(&self, key: &str) -> Result<DeleteOutcome> {
        self.allowed().await?;
        let deleted = self.inner.delete(key).await;
        self.note(deleted, |_| true)
    }

    async fn delete_many(&self, keys: &[String]) -> Result<DeleteOutcome> {
        self.allowed().await?;
        let deleted = self.inner.delete_many(keys).await;
        self.note(deleted, |_| true)
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> Result<Cas> {
        self.allowed().await?;
        let deleted = self.inner.delete_cas(key, expected_etag).await;
        self.note(deleted, |cas| *cas == Cas::Ok)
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
        self.allowed().await?;
        let written = self.inner.put_stream(key, source).await;
        self.note(written, |()| true)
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

    /// Itself, because a batch given straight to the backend below would be
    /// written unasked.
    fn as_atomic(&self) -> Option<&dyn AtomicBackend> {
        self.inner.as_atomic().map(|_| self as &dyn AtomicBackend)
    }

    fn as_range(&self) -> Option<&dyn RangeBackend> {
        self.inner.as_range()
    }

    fn as_spool(&self) -> Option<&SpooledBackend> {
        self.inner.as_spool()
    }
}

#[async_trait]
impl AtomicBackend for GuardedWrites {
    async fn commit_batch(&self, ops: Vec<BatchOp>) -> Result<BatchOutcome> {
        let inner = self
            .inner
            .as_atomic()
            .ok_or_else(|| anyhow::anyhow!("the backend takes no batches"))?;
        self.allowed().await?;
        let written = inner.commit_batch(ops).await;
        self.note(written, |outcome| *outcome == BatchOutcome::Applied)
    }
}
