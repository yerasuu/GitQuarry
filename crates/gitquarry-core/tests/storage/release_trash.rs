use gitquarry_core::app::ResolvedRepo;
use gitquarry_core::domain::release::remove_asset;
use gitquarry_core::storage::remote::*;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_i18n::Locale;
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{backend, cipher};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

const PREFIX: &str = "repos/trash-uid";

const CAUSE: TrashCause<'static> = TrashCause {
    deleted_by: "mirror:m1",
    reason: "deleted on the remote",
    origin: "mirror:m1",
};

fn remote(backend: &Arc<dyn Backend>) -> Remote {
    Remote::new(backend.clone(), PREFIX.to_string(), cipher())
}

/// Uploads `bytes` as asset `filename` of `tag` and appends it to the
/// release, creating the release if it has none, the way
/// `domain::release::add_asset` lays it out. Returns the asset's object.
async fn add_asset(remote: &Remote, tag: &str, filename: &str, bytes: &[u8], dir: &Path) -> String {
    let object = unique_asset_object(filename);
    let source = dir.join(&object);
    tokio::fs::write(&source, bytes).await.unwrap();
    remote.upload_asset(tag, &object, &source).await.unwrap();
    let (mut release, etag) = remote.get_release(tag).await.unwrap();
    release.tag = tag.to_string();
    release.title = format!("Release {tag}");
    release.assets.push(AssetMeta {
        filename: filename.to_string(),
        size: bytes.len() as u64,
        sha256: "0".repeat(64),
        uploaded_at: "2026-12-01T00:00:00Z".to_string(),
        uploaded_by: "alice".to_string(),
        signature: None,
        signature_verified: false,
        object: Some(object.clone()),
    });
    assert_eq!(remote.put_release(&release, etag.as_deref()).await.unwrap(), Cas::Ok);
    object
}

async fn download(remote: &Remote, tag: &str, object: &str, dir: &Path) -> anyhow::Result<Vec<u8>> {
    let dest = dir.join(format!("download-{object}"));
    remote.download_asset(tag, object, &dest).await?;
    Ok(tokio::fs::read(&dest).await?)
}

fn refusal(err: &anyhow::Error) -> &TrashRefusal {
    err.downcast_ref::<TrashRefusal>()
        .unwrap_or_else(|| panic!("expected a TrashRefusal, got {err:#}"))
}

#[tokio::test]
async fn trash_then_restore_gives_back_the_same_release_and_bytes() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    let bytes: Vec<u8> = (0..(3 * 1024 * 1024 + 11)).map(|i| (i % 253) as u8).collect();
    let object = add_asset(&remote, "v1.0", "app.tar.gz", &bytes, dir.path()).await;

    let id = remote.trash_release("v1.0", CAUSE).await.unwrap();

    assert_eq!(remote.get_release("v1.0").await.unwrap().1, None);
    assert!(remote.list_release_tags().await.unwrap().is_empty());
    let trash = remote.list_release_trash(Some("v1.0")).await.unwrap();
    assert_eq!(trash.len(), 1);
    assert_eq!(trash[0].id, id);
    let record = &trash[0].record;
    assert_eq!(record.kind, TrashKind::Release);
    assert_eq!(record.status, TrashStatus::Trashed);
    assert_eq!(record.deleted_by, "mirror:m1");
    assert_eq!(record.origin, "mirror:m1");
    assert_eq!(record.reason, "deleted on the remote");
    assert!(record.deleted_at > 0);
    assert_eq!(record.meta.title, "Release v1.0");

    assert_eq!(remote.restore_release(&id).await.unwrap(), Cas::Ok);

    let (release, etag) = remote.get_release("v1.0").await.unwrap();
    assert!(etag.is_some());
    assert_eq!(release.title, "Release v1.0");
    assert_eq!(release.assets.len(), 1);
    assert_eq!(release.assets[0].object_name(), object);
    assert_eq!(download(&remote, "v1.0", &object, dir.path()).await.unwrap(), bytes);
    let trash = remote.list_release_trash(None).await.unwrap();
    assert_eq!(trash[0].record.status, TrashStatus::Restored);
    let again = remote.restore_release(&id).await.unwrap_err();
    assert!(matches!(refusal(&again), TrashRefusal::NotTrashed(_)));
}

#[tokio::test]
async fn restore_is_refused_while_the_tag_has_a_live_release() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    add_asset(&remote, "v2", "old.bin", b"old bytes", dir.path()).await;
    let id = remote.trash_release("v2", CAUSE).await.unwrap();
    let newer = add_asset(&remote, "v2", "new.bin", b"new bytes", dir.path()).await;

    assert_eq!(remote.restore_release(&id).await.unwrap(), Cas::Conflict);

    let (release, _) = remote.get_release("v2").await.unwrap();
    assert_eq!(release.assets.len(), 1);
    assert_eq!(release.assets[0].object_name(), newer);
    let trash = remote.list_release_trash(Some("v2")).await.unwrap();
    assert_eq!(trash[0].record.status, TrashStatus::Trashed);
}

#[tokio::test]
async fn asset_trash_and_restore_keep_the_release_and_the_bytes() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    add_asset(&remote, "v3", "keep.bin", b"kept", dir.path()).await;
    let trashed = add_asset(&remote, "v3", "drop.bin", b"dropped then back", dir.path()).await;

    let id = remote.trash_asset("v3", "drop.bin", CAUSE).await.unwrap();

    let (release, _) = remote.get_release("v3").await.unwrap();
    let names: Vec<_> = release.assets.iter().map(|a| a.filename.as_str()).collect();
    assert_eq!(names, ["keep.bin"]);
    let trash = remote.list_release_trash(Some("v3")).await.unwrap();
    assert_eq!(trash[0].record.kind, TrashKind::Asset);
    assert_eq!(trash[0].record.meta.assets.len(), 1);
    assert_eq!(trash[0].record.meta.assets[0].filename, "drop.bin");

    assert_eq!(remote.restore_release(&id).await.unwrap(), Cas::Ok);

    let (release, _) = remote.get_release("v3").await.unwrap();
    let names: Vec<_> = release.assets.iter().map(|a| a.filename.as_str()).collect();
    assert_eq!(names, ["keep.bin", "drop.bin"]);
    assert_eq!(
        download(&remote, "v3", &trashed, dir.path()).await.unwrap(),
        b"dropped then back"
    );
}

#[tokio::test]
async fn asset_restore_is_refused_when_the_filename_is_taken_again() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    add_asset(&remote, "v4", "a.bin", b"first", dir.path()).await;
    let id = remote.trash_asset("v4", "a.bin", CAUSE).await.unwrap();
    add_asset(&remote, "v4", "a.bin", b"second", dir.path()).await;

    assert_eq!(remote.restore_release(&id).await.unwrap(), Cas::Conflict);

    let missing = remote.trash_asset("v4", "nope.bin", CAUSE).await.unwrap_err();
    assert!(matches!(refusal(&missing), TrashRefusal::NoAsset { .. }));
    let no_release = remote.trash_release("v404", CAUSE).await.unwrap_err();
    assert!(matches!(refusal(&no_release), TrashRefusal::NoRelease { .. }));
}

#[tokio::test]
async fn trash_at_an_etag_is_refused_once_the_release_moved_on() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    add_asset(&remote, "v11", "a.bin", b"a", dir.path()).await;
    let (_, decided) = remote.get_release("v11").await.unwrap();
    let decided = decided.unwrap();
    add_asset(&remote, "v11", "b.bin", b"b", dir.path()).await;

    let stale = remote.trash_release_at("v11", &decided, CAUSE).await.unwrap_err();

    assert!(matches!(refusal(&stale), TrashRefusal::Changed { .. }));
    let (release, current) = remote.get_release("v11").await.unwrap();
    assert_eq!(release.assets.len(), 2);
    assert!(remote.list_release_trash(Some("v11")).await.unwrap().is_empty());
    let id = remote.trash_release_at("v11", &current.unwrap(), CAUSE).await.unwrap();
    assert_eq!(remote.get_release("v11").await.unwrap().1, None);
    assert_eq!(remote.list_release_trash(Some("v11")).await.unwrap()[0].id, id);
    let gone = remote.trash_release_at("v11", &decided, CAUSE).await.unwrap_err();
    assert!(matches!(refusal(&gone), TrashRefusal::NoRelease { .. }));
}

#[tokio::test]
async fn trash_asset_at_a_sha256_is_refused_once_the_asset_was_replaced() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    add_asset(&remote, "v12", "a.bin", b"a", dir.path()).await;
    let decided = "0".repeat(64);
    let (mut release, etag) = remote.get_release("v12").await.unwrap();
    release.assets[0].sha256 = "1".repeat(64);
    assert_eq!(remote.put_release(&release, etag.as_deref()).await.unwrap(), Cas::Ok);

    let stale = remote
        .trash_asset_at("v12", "a.bin", &decided, CAUSE)
        .await
        .unwrap_err();

    assert!(matches!(refusal(&stale), TrashRefusal::Changed { .. }));
    assert_eq!(remote.get_release("v12").await.unwrap().0.assets.len(), 1);
    assert!(remote.list_release_trash(Some("v12")).await.unwrap().is_empty());
    let id = remote
        .trash_asset_at("v12", "a.bin", &"1".repeat(64), CAUSE)
        .await
        .unwrap();
    assert!(remote.get_release("v12").await.unwrap().0.assets.is_empty());
    assert_eq!(remote.list_release_trash(Some("v12")).await.unwrap()[0].id, id);
}

#[tokio::test]
async fn two_assets_trashed_in_the_same_second_get_their_own_records() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    add_asset(&remote, "v5", "a.bin", b"a", dir.path()).await;
    add_asset(&remote, "v5", "b.bin", b"b", dir.path()).await;

    let first = remote.trash_asset("v5", "a.bin", CAUSE).await.unwrap();
    let second = remote.trash_asset("v5", "b.bin", CAUSE).await.unwrap();

    assert_ne!(first, second);
    assert_eq!(remote.list_release_trash(Some("v5")).await.unwrap().len(), 2);
}

/// The trash leaves the objects under `releases/<tag>/assets/`, which a new
/// release of the same tag shares: deleting that one must not sweep them.
#[tokio::test]
async fn deleting_a_new_release_of_a_trashed_tag_keeps_the_trashed_objects() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    let old = add_asset(&remote, "v9", "old.bin", b"trashed bytes", dir.path()).await;
    let id = remote.trash_release("v9", CAUSE).await.unwrap();
    let new = add_asset(&remote, "v9", "new.bin", b"replacement", dir.path()).await;
    let stray = dir.path().join("stray");
    tokio::fs::write(&stray, b"lost a CAS").await.unwrap();
    remote.upload_asset("v9", "stray-object", &stray).await.unwrap();

    remote.delete_release("v9").await.unwrap();

    assert_eq!(remote.get_release("v9").await.unwrap().1, None);
    assert!(download(&remote, "v9", &new, dir.path()).await.is_err());
    assert!(download(&remote, "v9", "stray-object", dir.path()).await.is_err());
    assert_eq!(
        download(&remote, "v9", &old, dir.path()).await.unwrap(),
        b"trashed bytes"
    );
    assert_eq!(remote.restore_release(&id).await.unwrap(), Cas::Ok);
    let (release, _) = remote.get_release("v9").await.unwrap();
    assert_eq!(release.assets[0].object_name(), old);
}

#[tokio::test]
async fn deleting_a_release_keeps_its_trashed_asset() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    let kept = add_asset(&remote, "v10", "kept.bin", b"in the trash", dir.path()).await;
    let live = add_asset(&remote, "v10", "live.bin", b"live", dir.path()).await;
    remote.trash_asset("v10", "kept.bin", CAUSE).await.unwrap();

    remote.delete_release("v10").await.unwrap();

    assert!(download(&remote, "v10", &live, dir.path()).await.is_err());
    assert_eq!(
        download(&remote, "v10", &kept, dir.path()).await.unwrap(),
        b"in the trash"
    );
}

#[tokio::test]
async fn purge_deletes_the_trashed_objects_and_the_record() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    let object = add_asset(&remote, "v6", "gone.bin", b"to be purged", dir.path()).await;
    let id = remote.trash_release("v6", CAUSE).await.unwrap();

    remote.purge_trashed(&id).await.unwrap();

    assert!(remote.list_release_trash(None).await.unwrap().is_empty());
    assert!(download(&remote, "v6", &object, dir.path()).await.is_err());
    let keys = backend.list_prefix(&format!("{PREFIX}/releases/v6/")).await.unwrap();
    assert!(keys.is_empty(), "left behind: {keys:?}");
    let gone = remote.purge_trashed(&id).await.unwrap_err();
    assert!(matches!(refusal(&gone), TrashRefusal::NoRecord(_)));
}

/// The restore wrote the release back but its record update was lost.
#[tokio::test]
async fn removing_an_asset_keeps_the_object_its_trash_record_lists() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket_dir.path());
    let remote = remote(&backend);
    let dir = tempfile::tempdir().unwrap();
    let object = add_asset(&remote, "v1", "app.bin", b"bytes", dir.path()).await;
    let (release, _) = remote.get_release("v1").await.unwrap();
    let id = remote.trash_release("v1", CAUSE).await.unwrap();
    assert_eq!(remote.put_release(&release, None).await.unwrap(), Cas::Ok);
    let repo = ResolvedRepo {
        uid: Uid::from("trash-uid".to_string()),
        remote: remote.clone(),
    };
    gitquarry_test_support::repo_config(backend.as_ref(), &cipher(), &repo.uid, "team/proj").await;

    let removed = remove_asset(&repo, "v1", "app.bin", Locale::En).await.unwrap();

    assert_eq!(removed, Cas::Ok);
    assert_eq!(download(&remote, "v1", &object, dir.path()).await.unwrap(), b"bytes");
    remote.delete_release("v1").await.unwrap();
    let _ = remote.restore_release(&id).await.unwrap();
    assert_eq!(download(&remote, "v1", &object, dir.path()).await.unwrap(), b"bytes");
}

/// The release no longer lists it, so nothing else would ever tell.
#[test]
fn a_removed_asset_the_bucket_keeps_is_told_and_logged() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let backend = Undeletable::over(backend(bucket_dir.path()), &format!("{PREFIX}/releases/"));
    let remote = remote(&backend);
    let object = runtime.block_on(add_asset(&remote, "v1", "app.bin", b"bytes", dir.path()));
    let repo = ResolvedRepo {
        uid: Uid::from("trash-uid".to_string()),
        remote: remote.clone(),
    };
    runtime.block_on(gitquarry_test_support::repo_config(
        backend.as_ref(),
        &cipher(),
        &repo.uid,
        "team/proj",
    ));

    let logged = gitquarry_test_support::warnings(|| {
        let removed = runtime.block_on(remove_asset(&repo, "v1", "app.bin", Locale::En));
        let error = format!("{:#}", removed.unwrap_err());
        assert!(error.contains("still in the bucket"), "{error}");
    });

    assert!(
        logged.contains(&format!("{PREFIX}/releases/v1/assets/{object}")),
        "{logged}"
    );
    let (release, _etag) = runtime.block_on(remote.get_release("v1")).unwrap();
    assert!(release.assets.is_empty());
}

#[tokio::test]
async fn a_purge_whose_record_the_bucket_keeps_is_an_error() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket_dir.path());
    let dir = tempfile::tempdir().unwrap();
    add_asset(&remote(&backend), "v1", "app.bin", b"bytes", dir.path()).await;
    let id = remote(&backend).trash_release("v1", CAUSE).await.unwrap();
    let records = backend
        .list_prefix("")
        .await
        .unwrap()
        .into_iter()
        .find(|(key, _)| key.contains("/release-trash/"))
        .unwrap()
        .0;

    let refusing = Undeletable::over(Arc::clone(&backend), &records);
    assert!(remote(&refusing).purge_trashed(&id).await.is_err());

    remote(&backend).purge_trashed(&id).await.unwrap();
    assert_eq!(remote(&backend).list_release_trash(None).await.unwrap().len(), 0);
}

#[tokio::test]
async fn purging_a_restored_record_keeps_the_live_objects() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    let object = add_asset(&remote, "v7", "live.bin", b"live again", dir.path()).await;
    let id = remote.trash_release("v7", CAUSE).await.unwrap();
    assert_eq!(remote.restore_release(&id).await.unwrap(), Cas::Ok);

    remote.purge_trashed(&id).await.unwrap();

    assert!(remote.list_release_trash(None).await.unwrap().is_empty());
    assert_eq!(
        download(&remote, "v7", &object, dir.path()).await.unwrap(),
        b"live again"
    );
}

#[tokio::test]
async fn record_ids_from_outside_must_name_a_trash_record() {
    for bad in ["", "-1", "76-", "7-1", "76-1/../x", "../../refs-1", "7G-1", "76-1a"] {
        assert!(bad.parse::<TrashId>().is_err(), "{bad:?} parsed");
    }
    assert_eq!(
        "7631-1700000000".parse::<TrashId>().unwrap().as_str(),
        "7631-1700000000"
    );
}

/// A record that doesn't open under the bucket's key fails every call that
/// reads it; nothing falls back to treating it as plaintext or as missing.
#[tokio::test]
async fn a_record_that_fails_to_decrypt_is_a_hard_error() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    add_asset(&remote, "v8", "x.bin", b"x", dir.path()).await;
    let id = remote.trash_release("v8", CAUSE).await.unwrap();
    let key = format!("{PREFIX}/release-trash/{id}.json");
    let (mut sealed, etag) = backend.get(&key).await.unwrap();
    let last = sealed.len() - 1;
    sealed[last] ^= 0x01;
    assert_eq!(backend.put_cas(&key, sealed, etag.as_deref()).await.unwrap(), Cas::Ok);

    assert!(remote.list_release_trash(Some("v8")).await.is_err());
    assert!(remote.list_release_trash(None).await.is_err());
    let restore = remote.restore_release(&id).await.unwrap_err();
    assert!(restore.downcast_ref::<TrashRefusal>().is_none());
    let purge = remote.purge_trashed(&id).await.unwrap_err();
    assert!(purge.downcast_ref::<TrashRefusal>().is_none());
    assert_eq!(remote.get_release("v8").await.unwrap().1, None);

    let object = add_asset(&remote, "v8", "y.bin", b"y", dir.path()).await;
    assert!(remote.delete_release("v8").await.is_err());
    assert!(remote.get_release("v8").await.unwrap().1.is_some());
    assert_eq!(download(&remote, "v8", &object, dir.path()).await.unwrap(), b"y");
}

/// The real backend, except that once the first trash record has been
/// written the next call on a release's metadata lets another writer
/// retitle the release, once: after answering a read, before a delete. That is the
/// window between the read a trash bases its record on and the delete that
/// follows, hit on demand rather than by timing.
#[derive(Debug)]
struct EditAfterRecord {
    inner: Arc<dyn Backend>,
    /// Idle, armed by the first record, fired by the edit.
    stage: AtomicU8,
}

impl EditAfterRecord {
    fn is_release(key: &str) -> bool {
        key.contains("/releases/") && key.ends_with("/meta.json")
    }

    async fn edit_if_armed(&self, key: &str) -> anyhow::Result<()> {
        if !Self::is_release(key)
            || self
                .stage
                .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return Ok(());
        }
        let other = remote(&self.inner);
        let (mut release, etag) = other.get_release("v9").await?;
        release.title = "Edited meanwhile".to_string();
        assert_eq!(other.put_release(&release, etag.as_deref()).await?, Cas::Ok);
        Ok(())
    }
}

#[async_trait::async_trait]
impl Backend for EditAfterRecord {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        let read = self.inner.get(key).await?;
        self.edit_if_armed(key).await?;
        Ok(read)
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        let cas = self.inner.put_cas(key, body, expected_etag).await?;
        if cas == Cas::Ok && key.contains("/release-trash/") {
            let _ = self.stage.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst);
        }
        Ok(cas)
    }

    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.edit_if_armed(key).await?;
        self.inner.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.edit_if_armed(key).await?;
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
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// An edit that lands after the trash read the release is not deleted with
/// it: the first record is dropped, and the one kept holds the edit.
#[tokio::test]
async fn an_edit_after_the_trash_read_is_kept() {
    let bucket = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = backend(bucket.path());
    add_asset(&remote(&store), "v9", "x.bin", b"x", dir.path()).await;
    let racing: Arc<dyn Backend> = Arc::new(EditAfterRecord {
        inner: Arc::clone(&store),
        stage: AtomicU8::new(0),
    });
    let remote = remote(&racing);

    let id = remote.trash_release("v9", CAUSE).await.unwrap();

    assert_eq!(remote.get_release("v9").await.unwrap().1, None);
    let trash = remote.list_release_trash(Some("v9")).await.unwrap();
    assert_eq!(trash.len(), 1, "the record of the stale read is dropped");
    assert_eq!(trash[0].id, id);
    assert_eq!(trash[0].record.meta.title, "Edited meanwhile");
    assert_eq!(remote.restore_release(&id).await.unwrap(), Cas::Ok);
    assert_eq!(remote.get_release("v9").await.unwrap().0.title, "Edited meanwhile");
}
