//! What a request asks of the bucket, for tests about how much it costs.

use gitquarry_core::storage::{Backend, Cas};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// One call that reached the bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    /// A whole object, streamed or not.
    Get(String),
    Put(String),
}

/// A bucket that notes each object read or written, in order. Under a cache, so
/// that it sees only what the cache doesn't answer.
#[derive(Debug)]
pub struct BucketCalls {
    inner: Arc<dyn Backend>,
    calls: Mutex<Vec<Call>>,
}

impl BucketCalls {
    pub fn over(inner: Arc<dyn Backend>) -> Arc<Self> {
        Arc::new(BucketCalls {
            inner,
            calls: Mutex::default(),
        })
    }

    /// The calls since the last time this was asked.
    pub fn take(&self) -> Vec<Call> {
        std::mem::take(&mut *self.calls.lock().expect("calls mutex poisoned"))
    }

    fn note(&self, call: Call) {
        self.calls.lock().expect("calls mutex poisoned").push(call);
    }
}

#[async_trait::async_trait]
impl Backend for BucketCalls {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.note(Call::Get(key.to_string()));
        self.inner.get(key).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.note(Call::Put(key.to_string()));
        self.inner.put_cas(key, body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.inner.delete_cas(key, expected_etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.note(Call::Put(key.to_string()));
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.note(Call::Get(key.to_string()));
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
