//! A purge against a create that takes the purged repo's name before the
//! purge is done with it. The race is run on demand by a backend, inside the
//! purge's own window, not by timing.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::remote::MANIFEST_SUFFIX;
use gitquarry_core::storage::{Backend, Cas, settings};
use gitquarry_test_support::ctx;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Notify;

const NAME: &str = "team/proj";

/// The real backend, except that whoever deletes the manifest `key` waits
/// right after: `reached` is notified, then `resume` lets it go on.
#[derive(Debug)]
struct PausedAfterManifestDelete {
    inner: Arc<dyn Backend>,
    key: String,
    reached: Notify,
    resume: Notify,
}

#[async_trait::async_trait]
impl Backend for PausedAfterManifestDelete {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.inner.put_cas(key, body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.inner.delete_cas(key, expected_etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        let outcome = self.inner.delete_many(keys).await?;
        if keys.contains(&self.key) {
            self.reached.notify_one();
            self.resume.notified().await;
        }
        Ok(outcome)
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

async fn create(ctx: &AppContext) -> ResolvedRepo {
    repo::create(ctx, NAME, None, None, None, Visibility::Public)
        .await
        .unwrap()
        .expect("the name is free")
}

#[tokio::test]
async fn a_purge_leaves_its_name_to_the_repo_created_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let other_host = ctx(&dir.path().join("other-host"));
    let purged = create(&other_host).await;
    repo::delete(&other_host, &purged, NAME).await.unwrap();
    let paused = Arc::new(PausedAfterManifestDelete {
        inner: Arc::clone(&other_host.backend),
        key: format!("repos/{}/{MANIFEST_SUFFIX}", purged.uid),
        reached: Notify::new(),
        resume: Notify::new(),
    });
    let purging = AppContext {
        backend: Arc::clone(&paused) as Arc<dyn Backend>,
        ..ctx(&dir.path().join("purging"))
    };
    let resolved = ResolvedRepo {
        uid: purged.uid.clone(),
        remote: purging.remote_for_uid(&purged.uid),
    };

    let (purge, successor) = tokio::join!(repo::purge(&purging, &resolved, NAME), async {
        paused.reached.notified().await;
        let successor = create(&other_host).await;
        paused.resume.notify_one();
        successor
    });

    purge.unwrap();
    let named = settings::resolve_repo_name(other_host.backend.as_ref(), &other_host.cipher, NAME)
        .await
        .unwrap();
    assert_eq!(named, Some(successor.uid));
}
