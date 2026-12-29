//! The storage driver of a config's `s3db` backend, for every binary that
//! opens a bucket.

use crate::files_keys::CollapsedKeys;
use anyhow::Result;
use s3db::{AtomicBackend, Backend, BackendConfig, Cas, DeleteOutcome, ListPage, LocalEngine, RangeBackend};
use std::path::Path;
use std::sync::Arc;
use tokio::io::AsyncWrite;

/// Builds the driver `config` names, as `s3db::build_backend`, with
/// [`Backend::delete_cas`] working on every endpoint.
///
/// `s3db` fails a direct one where the endpoint ignores the condition
/// (MinIO, R2), which is how a claim, a package version or a group is removed
/// here. An `s3`/`r2` driver is wrapped; a `local` one still answers `as_any` as
/// the `s3db` type it is.
///
/// # Errors
///
/// Parameters the driver can't be built with, such as a malformed endpoint.
pub(crate) fn build_driver(config: &BackendConfig) -> Result<Arc<dyn Backend>> {
    let driver = s3db::build_backend(config)?;
    Ok(match config {
        BackendConfig::S3(_) | BackendConfig::R2(_) => Arc::new(RemoteDriver(driver)),
        #[allow(deprecated)] // still what a directory without `engine` is on
        BackendConfig::Local(local) if local.engine == LocalEngine::Files => Arc::new(CollapsedKeys(driver)),
        _ => driver,
    })
}

/// Where `s3db` keeps records under keys that are never used again. It asks for a
/// conditional delete of those too, and takes the refusal as the sign to delete them
/// its own way. With a marker instead they would stay in the bucket for good.
const RECORDS_OF_S3DB: [&str; 4] = ["/.deleted/", "/.expiry/", "/.expiry-at/", "/.history/"];

#[derive(Debug)]
struct RemoteDriver(Arc<dyn Backend>);

#[async_trait::async_trait]
impl Backend for RemoteDriver {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_atomic(&self) -> Option<&dyn AtomicBackend> {
        self.0.as_atomic()
    }

    fn as_range(&self) -> Option<&dyn RangeBackend> {
        self.0.as_range()
    }

    fn as_spool(&self) -> Option<&s3db::SpooledBackend> {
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
        self.0.get_range(key, offset, len).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> Result<Cas> {
        self.0.put_cas(key, body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> Result<DeleteOutcome> {
        self.0.delete(key).await
    }

    /// [`s3db::delete_object_cas`], which where the endpoint can't delete on condition
    /// leaves a marker that every reader takes for no object.
    async fn delete_cas(&self, key: &str, expected_etag: &str) -> Result<Cas> {
        if RECORDS_OF_S3DB.iter().any(|dir| key.contains(dir)) {
            return self.0.delete_cas(key, expected_etag).await;
        }
        s3db::delete_object_cas(self.0.as_ref(), key, expected_etag).await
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
        self.0.get_stream(key, dest).await
    }

    async fn get_stream_to(&self, key: &str, dest: &mut (dyn AsyncWrite + Send + Unpin)) -> Result<()> {
        self.0.get_stream_to(key, dest).await
    }
}
