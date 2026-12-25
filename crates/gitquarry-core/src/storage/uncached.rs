//! Reads past the backend's read cache, for a decision that can't be taken back.

use super::{Backend, Cas, is_stored};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use s3db::{DeleteOutcome, ListPage};
use std::path::Path;
use std::sync::Arc;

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
