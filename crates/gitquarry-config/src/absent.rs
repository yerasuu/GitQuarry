//! Reads of an object that isn't in the bucket.

use anyhow::Result;
use s3db::{AtomicBackend, Backend, Cas, DeleteOutcome, ErrorKind, ListPage, RangeBackend, SpooledBackend};
use std::path::Path;
use std::sync::Arc;
use tokio::io::AsyncWrite;

/// Fails a read of a missing object with an error marked as final.
///
/// Every driver says [`ErrorKind::NotFound`] when a download finds no object,
/// but not that asking again is useless, and the layers above take that for a
/// bucket in trouble: five in a row, such as the packs a repack has just
/// replaced, open the circuit breaker and every read of the process fails for
/// ten seconds.
#[derive(Debug)]
pub(crate) struct AbsentIsFinal(pub(crate) Arc<dyn Backend>);

fn settled<T>(read: Result<T>) -> Result<T> {
    read.map_err(|e| match ErrorKind::of(&e) {
        ErrorKind::NotFound => ErrorKind::NotFound.tag(s3db::backend::permanent(e)),
        _ => e,
    })
}

#[async_trait::async_trait]
impl Backend for AbsentIsFinal {
    fn as_any(&self) -> &dyn std::any::Any {
        self.0.as_any()
    }

    fn as_atomic(&self) -> Option<&dyn AtomicBackend> {
        self.0.as_atomic()
    }

    fn as_range(&self) -> Option<&dyn RangeBackend> {
        self.0.as_range()
    }

    fn as_spool(&self) -> Option<&SpooledBackend> {
        self.0.as_spool()
    }

    fn evict(&self, key: &str) {
        self.0.evict(key);
    }

    async fn get(&self, key: &str) -> Result<(Vec<u8>, Option<String>)> {
        self.0.get(key).await
    }

    async fn get_uncached(&self, key: &str) -> Result<(Vec<u8>, Option<String>)> {
        self.0.get_uncached(key).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        settled(self.0.get_range(key, offset, len).await)
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> Result<Cas> {
        self.0.put_cas(key, body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> Result<DeleteOutcome> {
        self.0.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> Result<Cas> {
        self.0.delete_cas(key, expected_etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> Result<DeleteOutcome> {
        self.0.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        self.0.list_prefix(prefix).await
    }

    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<ListPage> {
        self.0.list_page(prefix, after, limit).await
    }

    async fn hides_nested_keys(&self) -> Result<bool> {
        self.0.hides_nested_keys().await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> Result<()> {
        self.0.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> Result<()> {
        settled(self.0.get_stream(key, dest).await)
    }

    async fn get_stream_to(&self, key: &str, dest: &mut (dyn AsyncWrite + Send + Unpin)) -> Result<()> {
        settled(self.0.get_stream_to(key, dest).await)
    }
}
