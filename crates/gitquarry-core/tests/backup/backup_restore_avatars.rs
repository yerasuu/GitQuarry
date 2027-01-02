//! A snapshot holds the user records but not the avatar images they name, and
//! changing an avatar deletes the old image: `snapshot::restore` must not leave
//! a user naming one that is gone.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user::{remove_avatar, set_avatar};
use gitquarry_core::auth::entities::User;
use gitquarry_core::backup::inventory::Selection;
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Outcome, Trigger};
use gitquarry_core::backup::restore_avatars::AvatarOutcome;
use gitquarry_core::backup::restore_repo::Mode;
use gitquarry_core::backup::snapshot::{self, DEFAULT_CLASSES, RestoreReport};
use gitquarry_core::storage::{Backend, Cas, list_all_keys};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{account, backend, ctx};
use std::path::Path;
use std::sync::Arc;

const OLD: &[u8] = b"\x89PNG\r\n\x1a\nold";
const NEW: &[u8] = b"\xff\xd8\xffnew";

async fn upload(ctx: &AppContext, dir: &Path, content_type: &str, image: &[u8]) {
    let source = dir.join("upload");
    std::fs::write(&source, image).unwrap();
    let stored = set_avatar(ctx, "alice", content_type, &source, Locale::En).await;
    assert_eq!(stored.unwrap(), Cas::Ok);
}

async fn alice(ctx: &AppContext) -> User {
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    user.unwrap()
}

/// What `/_avatar/alice` serves: the type in the record and the image it names.
async fn shown(ctx: &AppContext, dir: &Path) -> (String, Vec<u8>) {
    let user = alice(ctx).await;
    let dest = dir.join("shown");
    ctx.avatar_remote()
        .download_avatar(user.avatar_object_name(), &dest)
        .await
        .unwrap();
    (user.avatar_content_type.unwrap(), std::fs::read(&dest).unwrap())
}

async fn capture(ctx: &AppContext, dest: &Arc<dyn Backend>) {
    let mut run = BackupRun::starting("self", Trigger::Cli);
    snapshot::capture(
        &ctx.backend(),
        &ctx.cipher,
        dest,
        &ctx.cipher,
        "snap1",
        &DEFAULT_CLASSES,
        2,
        &mut run,
    )
    .await
    .unwrap();
    run.finish();
    assert_eq!(run.outcome, Outcome::Ok, "{:?}", run.failures);
}

async fn restore(ctx: &AppContext, from: &Arc<dyn Backend>, mode: Mode) -> RestoreReport {
    snapshot::restore(from, &ctx.cipher, ctx.backend().as_ref(), &ctx.cipher, "snap1", mode)
        .await
        .unwrap()
}

/// Restores twice, the first time dry, which must announce the same and write
/// nothing.
async fn restore_expecting(ctx: &AppContext, from: &Arc<dyn Backend>, expected: AvatarOutcome) {
    let live = ctx.backend();
    let (keys, before) = (list_all_keys(live.as_ref(), "").await.unwrap(), alice(ctx).await);
    for mode in [Mode::DryRun, Mode::Apply] {
        let dry_run = mode == Mode::DryRun;
        let report = restore(ctx, from, mode).await;
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.restored + report.kept, report.manifest.objects);
        let [avatar] = &report.avatars[..] else {
            panic!("{:?}", report.avatars);
        };
        assert_eq!((avatar.username.as_str(), avatar.outcome), ("alice", expected));
        if dry_run {
            assert_eq!(list_all_keys(live.as_ref(), "").await.unwrap(), keys);
            assert_eq!(alice(ctx).await.avatar_object, before.avatar_object);
        }
    }
}

#[tokio::test]
async fn an_avatar_changed_since_the_snapshot_comes_back_from_the_replica() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let backup = backend(&dir.path().join("backup"));
    let _ = ctx
        .backend()
        .put_cas(".conf/encryption.json", b"{\"salt\":\"abc\"}".to_vec(), None)
        .await
        .unwrap();
    account(&ctx, "alice", None).await;
    upload(&ctx, dir.path(), "image/png", OLD).await;
    let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);
    replica::sync(
        &ctx.backend(),
        &ctx.cipher,
        &backup,
        Selection::default(),
        2,
        ReplicaFloor::Keep,
        &mut run,
    )
    .await
    .unwrap();
    run.finish();
    assert_eq!(run.outcome, Outcome::Ok, "{:?}", run.failures);
    capture(&ctx, &backup).await;
    upload(&ctx, dir.path(), "image/jpeg", NEW).await;

    restore_expecting(&ctx, &backup, AvatarOutcome::FromReplica).await;

    assert_eq!(shown(&ctx, dir.path()).await, ("image/png".to_string(), OLD.to_vec()));
}

/// With no replica, the rest of the record still goes back to the snapshot's.
#[tokio::test]
async fn an_avatar_whose_old_image_is_gone_stays_as_it_is_now() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let live = ctx.backend();
    account(&ctx, "alice", None).await;
    upload(&ctx, dir.path(), "image/png", OLD).await;
    capture(&ctx, &live).await;
    upload(&ctx, dir.path(), "image/jpeg", NEW).await;
    let (mut changed, etag) = access::get_user(live.as_ref(), &ctx.cipher, "alice").await.unwrap();
    changed.as_mut().unwrap().locale_default = "es".to_string();
    let put = access::put_user(live.as_ref(), &ctx.cipher, &changed.unwrap(), etag.as_deref()).await;
    assert_eq!(put.unwrap(), Cas::Ok);

    restore_expecting(&ctx, &live, AvatarOutcome::KeptLive).await;

    assert_eq!(shown(&ctx, dir.path()).await, ("image/jpeg".to_string(), NEW.to_vec()));
    let user = alice(&ctx).await;
    assert_eq!(user.locale_default, "");
    // What `fsck` keeps is what a record names.
    assert_eq!(
        list_all_keys(live.as_ref(), "avatars/").await.unwrap(),
        [format!("avatars/{}", user.avatar_object_name())]
    );
}

#[tokio::test]
async fn an_avatar_removed_since_the_snapshot_and_held_nowhere_stays_removed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let live = ctx.backend();
    account(&ctx, "alice", None).await;
    upload(&ctx, dir.path(), "image/png", OLD).await;
    capture(&ctx, &live).await;
    assert_eq!(remove_avatar(&ctx, "alice", Locale::En).await.unwrap(), Cas::Ok);

    restore_expecting(&ctx, &live, AvatarOutcome::Removed).await;

    let user = alice(&ctx).await;
    assert_eq!((user.avatar_content_type, user.avatar_object), (None, None));
}

#[tokio::test]
async fn an_avatar_still_in_use_is_restored_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let live = ctx.backend();
    account(&ctx, "alice", None).await;
    upload(&ctx, dir.path(), "image/png", OLD).await;
    capture(&ctx, &live).await;

    let report = restore(&ctx, &live, Mode::Apply).await;

    assert!(report.avatars.is_empty(), "{:?}", report.avatars);
    assert_eq!(shown(&ctx, dir.path()).await, ("image/png".to_string(), OLD.to_vec()));
}

#[tokio::test]
async fn a_damaged_image_at_the_replica_is_reported_and_not_restored() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let backup = backend(&dir.path().join("backup"));
    account(&ctx, "alice", None).await;
    upload(&ctx, dir.path(), "image/png", OLD).await;
    capture(&ctx, &backup).await;
    let old = format!("avatars/{}", alice(&ctx).await.avatar_object_name());
    let _ = backup.put_cas(&old, b"damaged".to_vec(), None).await.unwrap();
    upload(&ctx, dir.path(), "image/jpeg", NEW).await;

    let report = restore(&ctx, &backup, Mode::Apply).await;

    let [failure] = &report.failures[..] else {
        panic!("{:?}", report.failures);
    };
    assert!(failure.starts_with(&old), "{failure}");
    assert_eq!(report.avatars[0].outcome, AvatarOutcome::KeptLive);
    assert_eq!(shown(&ctx, dir.path()).await, ("image/jpeg".to_string(), NEW.to_vec()));
}
