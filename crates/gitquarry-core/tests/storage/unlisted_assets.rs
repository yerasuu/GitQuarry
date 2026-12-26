//! Which bytes of release assets a sweep takes for nobody's, and when it
//! deletes them.

use gitquarry_core::domain::unfinished_creation::{Action, MIN_QUIET_SECS};
use gitquarry_core::storage::remote::*;
use gitquarry_core::storage::{Backend, Cas, list_all_keys};
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{backend, cipher};
use std::path::Path;
use std::sync::Arc;

const PREFIX: &str = "repos/0123456789abcdef0123456789abcdef";
const NOW: u64 = 1_800_000_000;
const A_DAY_LATER: u64 = NOW + MIN_QUIET_SECS;

const CAUSE: TrashCause<'static> = TrashCause {
    deleted_by: "alice",
    reason: "deleted by hand",
    origin: "web",
};

fn remote(backend: &Arc<dyn Backend>) -> Remote {
    Remote::new(backend.clone(), PREFIX.to_string(), cipher())
}

/// The first half of an upload. Returns the object's key.
async fn upload(remote: &Remote, tag: &str, object: &str, dir: &Path) -> String {
    let source = dir.join("source");
    tokio::fs::write(&source, b"bytes").await.unwrap();
    remote.upload_asset(tag, object, &source).await.unwrap();
    format!("{PREFIX}/releases/{tag}/assets/{object}")
}

/// The second half. `object` is `None` for an asset of a version that named the
/// object by its file name.
async fn list(remote: &Remote, tag: &str, filename: &str, object: Option<&str>) {
    let (mut release, etag) = remote.get_release(tag).await.unwrap();
    release.tag = tag.to_string();
    release.assets.push(AssetMeta {
        filename: filename.to_string(),
        size: 5,
        sha256: "0".repeat(64),
        uploaded_at: "2026-12-01T00:00:00Z".to_string(),
        uploaded_by: "alice".to_string(),
        signature: None,
        signature_verified: false,
        object: object.map(str::to_string),
    });
    assert_eq!(remote.put_release(&release, etag.as_deref()).await.unwrap(), Cas::Ok);
}

async fn sweep(remote: &Remote, action: Action, now: u64) -> Vec<(String, UnlistedState)> {
    let found = remote.sweep_unlisted_assets(action, now).await.unwrap();
    found.into_iter().map(|asset| (asset.key, asset.state)).collect()
}

async fn keys(backend: &Arc<dyn Backend>) -> Vec<String> {
    let mut keys = list_all_keys(backend.as_ref(), "").await.unwrap();
    keys.sort();
    keys
}

#[tokio::test]
async fn an_unlisted_asset_is_deleted_a_day_after_it_was_noted() {
    let (bucket, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    let key = upload(&remote, "v1", &unique_asset_object("a.bin"), dir.path()).await;
    let before = keys(&backend).await;

    let found = sweep(&remote, Action::Report, NOW).await;
    assert_eq!(found, [(key.clone(), UnlistedState::NotNoted)]);
    assert_eq!(keys(&backend).await, before, "a report wrote something");

    let waiting = |secs| [(key.clone(), UnlistedState::Waiting { secs })];
    assert_eq!(sweep(&remote, Action::Apply, NOW).await, waiting(MIN_QUIET_SECS));
    assert_eq!(sweep(&remote, Action::Apply, A_DAY_LATER - 1).await, waiting(1));
    // A clock that went back.
    assert_eq!(sweep(&remote, Action::Apply, NOW - 9).await, waiting(MIN_QUIET_SECS));

    let found = sweep(&remote, Action::Report, A_DAY_LATER).await;
    assert_eq!(found, [(key.clone(), UnlistedState::Removable)]);
    assert!(keys(&backend).await.contains(&key));

    let found = sweep(&remote, Action::Apply, A_DAY_LATER).await;
    assert_eq!(found, [(key.clone(), UnlistedState::Removed)]);
    let others: Vec<_> = before.into_iter().filter(|k| *k != key).collect();
    assert_eq!(keys(&backend).await, others, "the asset or its note stayed");
}

#[tokio::test]
async fn an_upload_that_finishes_after_it_was_noted_keeps_its_bytes() {
    let (bucket, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    let object = unique_asset_object("a.bin");
    let key = upload(&remote, "v1", &object, dir.path()).await;
    sweep(&remote, Action::Apply, NOW).await;
    list(&remote, "v1", "a.bin", Some(&object)).await;
    let started_later = upload(&remote, "v1", &unique_asset_object("b.bin"), dir.path()).await;

    let found = sweep(&remote, Action::Apply, A_DAY_LATER).await;

    let secs = MIN_QUIET_SECS;
    assert_eq!(found, [(started_later.clone(), UnlistedState::Waiting { secs })]);
    let left = keys(&backend).await;
    assert!(left.contains(&key) && left.contains(&started_later), "{left:?}");
}

#[tokio::test]
async fn what_a_release_or_its_trash_lists_is_never_found() {
    let (bucket, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    // The metadata of the last one is where an asset of `v1` would be.
    for tag in ["v1", "rel/2026/v1", "v1/assets"] {
        let object = unique_asset_object("a.bin");
        upload(&remote, tag, &object, dir.path()).await;
        list(&remote, tag, "a.bin", Some(&object)).await;
    }
    upload(&remote, "old", "named-by-file.bin", dir.path()).await;
    list(&remote, "old", "named-by-file.bin", None).await;
    for tag in ["trashed", "asset-trashed", "restored"] {
        let object = unique_asset_object("a.bin");
        upload(&remote, tag, &object, dir.path()).await;
        list(&remote, tag, "a.bin", Some(&object)).await;
    }
    remote.trash_release("trashed", CAUSE).await.unwrap();
    remote.trash_asset("asset-trashed", "a.bin", CAUSE).await.unwrap();
    let id = remote.trash_release("restored", CAUSE).await.unwrap();
    assert_eq!(remote.restore_release(&id).await.unwrap(), Cas::Ok);
    let before = keys(&backend).await;

    for now in [NOW, A_DAY_LATER] {
        assert_eq!(sweep(&remote, Action::Apply, now).await, []);
    }

    assert_eq!(keys(&backend).await, before);
}

#[tokio::test]
async fn nothing_is_deleted_while_a_release_cannot_be_read() {
    let (bucket, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let backend = backend(bucket.path());
    let remote = remote(&backend);
    let key = upload(&remote, "v1", &unique_asset_object("a.bin"), dir.path()).await;
    sweep(&remote, Action::Apply, NOW).await;
    let meta = format!("{PREFIX}/releases/v1/meta.json");
    let _ = backend.put_cas(&meta, b"damaged".to_vec(), None).await.unwrap();

    let swept = remote.sweep_unlisted_assets(Action::Apply, A_DAY_LATER).await;

    let err = format!("{:#}", swept.unwrap_err());
    assert!(err.contains("reading release v1"), "{err}");
    assert!(keys(&backend).await.contains(&key));
}

#[tokio::test]
async fn an_asset_the_bucket_refuses_to_delete_stays_noted() {
    let (bucket, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let backend = backend(bucket.path());
    let key = upload(&remote(&backend), "v1", &unique_asset_object("a.bin"), dir.path()).await;
    let refusing: Arc<dyn Backend> = Undeletable::over(Arc::clone(&backend), PREFIX);
    sweep(&remote(&refusing), Action::Apply, NOW).await;

    let found = sweep(&remote(&refusing), Action::Apply, A_DAY_LATER).await;
    assert!(matches!(&found[..], [(_, UnlistedState::Failed(_))]), "{found:?}");

    let found = sweep(&remote(&backend), Action::Apply, A_DAY_LATER).await;
    assert_eq!(found, [(key, UnlistedState::Removed)]);
}
