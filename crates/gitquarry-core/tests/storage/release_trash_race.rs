//! A restore, a purge and a trash of the same release, interleaved on demand
//! by a backend that runs one inside the other's window instead of by timing.

use gitquarry_core::storage::remote::*;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::{backend, cipher};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

const PREFIX: &str = "repos/trash-race-uid";
const TAG: &str = "v1";

const CAUSE: TrashCause<'static> = TrashCause {
    deleted_by: "alice",
    reason: "cleanup",
    origin: "web",
};

fn remote(backend: &Arc<dyn Backend>) -> Remote {
    Remote::new(backend.clone(), PREFIX.to_string(), cipher())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Window {
    /// The purge has read the live release it keeps objects for but not
    /// claimed the record yet; a restore runs first.
    RestoreAfterPurgeReadsRelease,
    /// The purge is about to delete the objects; a restore runs first.
    RestoreBeforePurgeDeletes,
    /// The restore is about to write the live release; a purge runs first.
    PurgeBeforeRestoreWritesRelease,
    /// The purge has read the trash and is about to read the live release;
    /// the live release is trashed first.
    TrashBetweenPurgeReads,
}

/// The real backend, except that once armed the first matching call on the
/// release's metadata runs the other operation on the same record, through
/// the unwrapped backend, and keeps its outcome.
#[derive(Debug)]
struct Interleave {
    inner: Arc<dyn Backend>,
    window: Window,
    armed: AtomicBool,
    id: OnceLock<TrashId>,
    other: OnceLock<Result<(), String>>,
}

impl Interleave {
    fn is_release(key: &str) -> bool {
        key == format!("{PREFIX}/releases/{TAG}/meta.json")
    }

    async fn fire(&self, key: &str, at: Window) {
        if Self::is_release(key) {
            self.run(at).await;
        }
    }

    async fn run(&self, at: Window) {
        if self.window != at || !self.armed.swap(false, Ordering::SeqCst) {
            return;
        }
        let id = self.id.get().expect("record id set before arming");
        let other = remote(&self.inner);
        let outcome = match at {
            Window::RestoreAfterPurgeReadsRelease | Window::RestoreBeforePurgeDeletes => {
                other.restore_release(id).await.map(|_| ())
            }
            Window::PurgeBeforeRestoreWritesRelease => other.purge_trashed(id).await,
            Window::TrashBetweenPurgeReads => other.trash_release(TAG, CAUSE).await.map(|_| ()),
        };
        let _ = self.other.set(outcome.map_err(|e| format!("{e:#}")));
    }
}

#[async_trait::async_trait]
impl Backend for Interleave {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.fire(key, Window::TrashBetweenPurgeReads).await;
        let read = self.inner.get(key).await?;
        self.fire(key, Window::RestoreAfterPurgeReadsRelease).await;
        Ok(read)
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.fire(key, Window::PurgeBeforeRestoreWritesRelease).await;
        self.inner.put_cas(key, body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.inner.delete_cas(key, expected_etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.run(Window::RestoreBeforePurgeDeletes).await;
        self.inner.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        let listed = self.inner.list_prefix(prefix).await?;
        // How a read past the cache ends when there is no live release.
        self.fire(prefix, Window::RestoreAfterPurgeReadsRelease).await;
        Ok(listed)
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.fire(key, Window::TrashBetweenPurgeReads).await;
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A release of [`TAG`] with one uploaded asset, trashed; returns the racing
/// backend, armed, and the asset's object.
async fn trashed(store: &Arc<dyn Backend>, dir: &Path, window: Window) -> (Arc<Interleave>, String) {
    let plain = remote(store);
    let object = "app-object".to_string();
    let source = dir.join(&object);
    tokio::fs::write(&source, b"asset bytes").await.unwrap();
    plain.upload_asset(TAG, &object, &source).await.unwrap();
    let release = ReleaseMeta {
        tag: TAG.to_string(),
        title: "Release v1".to_string(),
        assets: vec![AssetMeta {
            filename: "app.bin".to_string(),
            size: 11,
            sha256: "0".repeat(64),
            uploaded_at: String::new(),
            uploaded_by: "alice".to_string(),
            signature: None,
            signature_verified: false,
            object: Some(object.clone()),
        }],
        ..Default::default()
    };
    assert_eq!(plain.put_release(&release, None).await.unwrap(), Cas::Ok);
    let id = plain.trash_release(TAG, CAUSE).await.unwrap();
    let racing = Arc::new(Interleave {
        inner: Arc::clone(store),
        window,
        armed: AtomicBool::new(true),
        id: OnceLock::new(),
        other: OnceLock::new(),
    });
    racing.id.set(id).unwrap();
    (racing, object)
}

/// A live release must never list an object that is gone.
async fn assert_live_release_is_whole(remote: &Remote, object: &str, dir: &Path) {
    let (release, etag) = remote.get_release(TAG).await.unwrap();
    if etag.is_some() {
        assert_eq!(release.assets[0].object_name(), object);
        let dest = dir.join("download");
        remote
            .download_asset(TAG, object, &dest)
            .await
            .expect("the live release lists an object the purge deleted");
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"asset bytes");
    }
}

#[tokio::test]
async fn a_restore_before_the_purge_claims_the_record_wins() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = backend(bucket.path());
    let (racing, object) = trashed(&store, dir.path(), Window::RestoreAfterPurgeReadsRelease).await;
    let as_dyn: Arc<dyn Backend> = racing.clone();
    let id = racing.id.get().unwrap().clone();

    let err = remote(&as_dyn).purge_trashed(&id).await.unwrap_err();

    assert!(err.to_string().contains("kept changing"), "{err:#}");
    racing
        .other
        .get()
        .expect("the restore ran inside the purge")
        .as_ref()
        .unwrap();
    let plain = remote(&store);
    assert!(plain.get_release(TAG).await.unwrap().1.is_some());
    assert_live_release_is_whole(&plain, &object, dir.path()).await;
}

#[tokio::test]
async fn a_restore_once_the_purge_is_deleting_is_refused() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = backend(bucket.path());
    let (racing, object) = trashed(&store, dir.path(), Window::RestoreBeforePurgeDeletes).await;
    let as_dyn: Arc<dyn Backend> = racing.clone();
    let id = racing.id.get().unwrap().clone();

    remote(&as_dyn).purge_trashed(&id).await.unwrap();

    let plain = remote(&store);
    assert_live_release_is_whole(&plain, &object, dir.path()).await;
    let restore = racing.other.get().expect("the restore ran inside the purge");
    let err = restore.as_ref().unwrap_err();
    assert!(err.contains("is not in the trash"), "{err}");
    assert_eq!(plain.get_release(TAG).await.unwrap().1, None);
    assert!(plain.list_release_trash(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_purge_during_a_restore_is_refused() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = backend(bucket.path());
    let (racing, object) = trashed(&store, dir.path(), Window::PurgeBeforeRestoreWritesRelease).await;
    let as_dyn: Arc<dyn Backend> = racing.clone();
    let id = racing.id.get().unwrap().clone();

    assert_eq!(remote(&as_dyn).restore_release(&id).await.unwrap(), Cas::Ok);

    let plain = remote(&store);
    assert_live_release_is_whole(&plain, &object, dir.path()).await;
    let purge = racing.other.get().expect("the purge ran inside the restore");
    let err = purge.as_ref().unwrap_err();
    assert!(err.contains("is not in the trash"), "{err}");
    assert!(plain.get_release(TAG).await.unwrap().1.is_some());
    let trash = plain.list_release_trash(None).await.unwrap();
    assert_eq!(trash[0].record.status, TrashStatus::Restored);
}

/// The live release lists the trashed record's object again, as a restore
/// whose record update was lost leaves it, and is trashed while the purge
/// reads what to keep: the new record must keep the object.
#[tokio::test]
async fn a_trash_during_a_purge_keeps_the_object_it_trashed() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = backend(bucket.path());
    let (racing, object) = trashed(&store, dir.path(), Window::TrashBetweenPurgeReads).await;
    let plain = remote(&store);
    let id = racing.id.get().unwrap().clone();
    let trashed = plain.list_release_trash(None).await.unwrap().remove(0).record.meta;
    assert_eq!(plain.put_release(&trashed, None).await.unwrap(), Cas::Ok);
    let as_dyn: Arc<dyn Backend> = racing.clone();

    let err = remote(&as_dyn).purge_trashed(&id).await.unwrap_err();

    assert!(err.to_string().contains("kept changing"), "{err:#}");
    racing
        .other
        .get()
        .expect("the trash ran inside the purge")
        .as_ref()
        .unwrap();
    let trash = plain.list_release_trash(None).await.unwrap();
    assert_eq!(trash.len(), 2);
    for entry in trash {
        assert_eq!(entry.record.status, TrashStatus::Trashed, "{}", entry.id);
    }

    plain.purge_trashed(&id).await.unwrap();
    let dest = dir.path().join("download");
    plain
        .download_asset(TAG, &object, &dest)
        .await
        .expect("the purge deleted an object another record holds");
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"asset bytes");
}
