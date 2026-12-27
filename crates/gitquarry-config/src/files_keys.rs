//! Keys with an empty segment on the `files` engine.
//!
//! `gitquarry-federation` files the instance's own secrets under an empty uid,
//! `.conf/peer-tokens//<peer>.json`, and they are sealed for that key. Here it
//! names the file of `.conf/peer-tokens/<peer>.json`, which the engine refuses
//! to create through any other spelling, so each key goes to it as the path it
//! stands for. Only that: on every other engine the two are different objects.

use anyhow::Result;
use s3db::{Backend, Cas, DeleteOutcome, ListPage};
use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;
use tokio::io::AsyncWrite;

#[derive(Debug)]
pub(crate) struct CollapsedKeys(pub(crate) Arc<dyn Backend>);

fn collapsed(key: &str) -> Cow<'_, str> {
    if key.contains("//") {
        let segments: Vec<&str> = key.split('/').filter(|segment| !segment.is_empty()).collect();
        return Cow::Owned(segments.join("/"));
    }
    Cow::Borrowed(key)
}

#[async_trait::async_trait]
impl Backend for CollapsedKeys {
    fn as_any(&self) -> &dyn std::any::Any {
        self.0.as_any()
    }

    async fn get(&self, key: &str) -> Result<(Vec<u8>, Option<String>)> {
        self.0.get(&collapsed(key)).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.0.get_range(&collapsed(key), offset, len).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> Result<Cas> {
        self.0.put_cas(&collapsed(key), body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> Result<DeleteOutcome> {
        self.0.delete(&collapsed(key)).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> Result<Cas> {
        self.0.delete_cas(&collapsed(key), expected_etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> Result<DeleteOutcome> {
        let keys: Vec<String> = keys.iter().map(|key| collapsed(key).into_owned()).collect();
        self.0.delete_many(&keys).await
    }

    // A prefix stays as it is: `a//` lists nothing, as opposed to everything
    // under `a/`, which is what the callers that know of these keys count on.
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
        self.0.put_stream(&collapsed(key), source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> Result<()> {
        self.0.get_stream(&collapsed(key), dest).await
    }

    async fn get_stream_to(&self, key: &str, dest: &mut (dyn AsyncWrite + Send + Unpin)) -> Result<()> {
        self.0.get_stream_to(&collapsed(key), dest).await
    }
}
