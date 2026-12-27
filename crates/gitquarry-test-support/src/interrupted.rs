//! A bucket where another request lands at one chosen moment, for a race that
//! can't be hit by timing alone.

use gitquarry_core::storage::{Backend, Cas};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The call an [`Interrupted`] bucket is interrupted at.
#[derive(Clone, Copy, PartialEq)]
pub enum Before {
    /// Of the whole object, not as a file.
    Get,
    Put,
    /// To any key that starts with the one given: the uid of what is being
    /// created isn't known beforehand.
    PutUnder,
    /// Conditional or not.
    Delete,
    /// Of a file, to any key that starts with the one given: a pack's name isn't
    /// known beforehand.
    Upload,
}

type Action = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

/// The bucket it wraps, where `action` happens right before the first `call`
/// on `key`: another request landing between a read and the write based on it.
pub struct Interrupted {
    inner: Arc<dyn Backend>,
    call: Before,
    key: String,
    skips: usize,
    calls: AtomicUsize,
    action: tokio::sync::Mutex<Option<Action>>,
}

impl Interrupted {
    pub fn new(
        inner: Arc<dyn Backend>,
        call: Before,
        key: impl Into<String>,
        action: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        Self {
            inner,
            call,
            key: key.into(),
            skips: 0,
            calls: AtomicUsize::new(0),
            action: tokio::sync::Mutex::new(Some(Box::pin(action))),
        }
    }

    /// Lets that many of the calls go by before the one `action` precedes.
    pub fn skipping(self, calls: usize) -> Self {
        Self { skips: calls, ..self }
    }

    /// Whether the action has run.
    pub async fn happened(&self) -> bool {
        self.action.lock().await.is_none()
    }

    async fn reached(&self, call: Before, key: &str) {
        let on_key = match call {
            Before::Upload | Before::PutUnder => key.starts_with(&self.key),
            Before::Get | Before::Put | Before::Delete => key == self.key,
        };
        if call == self.call && on_key {
            if self.calls.fetch_add(1, Ordering::SeqCst) < self.skips {
                return;
            }
            let action = self.action.lock().await.take();
            if let Some(action) = action {
                action.await;
            }
        }
    }
}

impl std::fmt::Debug for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Interrupted").field("key", &self.key).finish()
    }
}

#[async_trait::async_trait]
impl Backend for Interrupted {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.reached(Before::Get, key).await;
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.reached(Before::Put, key).await;
        self.reached(Before::PutUnder, key).await;
        self.inner.put_cas(key, body, expected_etag).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.reached(Before::Delete, key).await;
        self.inner.delete(key).await
    }
    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.reached(Before::Delete, key).await;
        self.inner.delete_cas(key, expected_etag).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }
    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.reached(Before::Upload, key).await;
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
