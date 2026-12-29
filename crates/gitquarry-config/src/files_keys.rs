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

/// The prefix that lists what is below `prefix`, for one that has an empty segment
/// with something after it, as `.conf/peer-tokens//.history/`. The engine lists
/// nothing there, and a purge that goes by listings would take the archived copies of
/// a deleted secret for gone.
///
/// `None` for one that goes to the engine as it is. That includes `a//`, which lists
/// nothing, as opposed to everything under `a/`: the callers that know of these keys
/// count on it.
fn listed_under(prefix: &str) -> Option<String> {
    if !prefix.contains("//") || prefix.ends_with("//") {
        return None;
    }
    let mut under = collapsed(prefix).into_owned();
    if prefix.ends_with('/') {
        under.push('/');
    }
    Some(under)
}

/// `key`, listed below `under`, as it is below `prefix`.
fn respelled(key: &str, under: &str, prefix: &str) -> String {
    format!("{prefix}{}", key.strip_prefix(under).unwrap_or(key))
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

    async fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        let Some(under) = listed_under(prefix) else {
            return self.0.list_prefix(prefix).await;
        };
        let mut entries = self.0.list_prefix(&under).await?;
        for (key, _) in &mut entries {
            *key = respelled(key, &under, prefix);
        }
        Ok(entries)
    }

    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<ListPage> {
        let Some(under) = listed_under(prefix) else {
            return self.0.list_page(prefix, after, limit).await;
        };
        let after = match after {
            // Before every key of the listing.
            Some(after) if after < prefix => None,
            Some(after) => match after.strip_prefix(prefix) {
                Some(rest) => Some(format!("{under}{rest}")),
                // Past all of them.
                None => return Ok(ListPage::default()),
            },
            None => None,
        };
        let mut page = self.0.list_page(&under, after.as_deref(), limit).await?;
        for (key, _) in &mut page.entries {
            *key = respelled(key, &under, prefix);
        }
        page.next_after = page.next_after.map(|next| respelled(&next, &under, prefix));
        Ok(page)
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
