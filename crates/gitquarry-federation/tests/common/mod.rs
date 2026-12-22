//! Shared test fixtures.

use s3db::{Backend, Cas};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Counts every read (object or listing) that reaches the bucket.
#[derive(Debug)]
pub struct CountingBackend {
    inner: Arc<dyn Backend>,
    reads: AtomicUsize,
}

impl CountingBackend {
    pub fn new(inner: Arc<dyn Backend>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            reads: AtomicUsize::new(0),
        })
    }

    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl Backend for CountingBackend {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.inner.put_cas(key, body, expected_etag).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.list_prefix(prefix).await
    }
    async fn put_stream(&self, key: &str, source: &std::path::Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &std::path::Path) -> anyhow::Result<()> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_stream(key, dest).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_range(key, offset, len).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
