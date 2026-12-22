//! `auth::access::check_quota` — the per-owner storage quota gate.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access::{self, put_group};
use gitquarry_core::auth::domain;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig};
use gitquarry_core::storage::remote::{AssetMeta, ReleaseMeta, TrashCause};
use gitquarry_core::storage::settings::{add_owner_index, put_repo_config};
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::account;

async fn seed_owned_repo(ctx: &AppContext, owner: &OwnerRef, pack_bytes: u64, lfs_bytes: u64) -> Uid {
    let uid = Uid::new();
    put_repo_config(
        ctx.backend().as_ref(),
        uid.as_str(),
        &RepoConfig {
            uid: uid.clone(),
            owner: Some(owner.clone()),
            pack_bytes,
            lfs_bytes,
            ..Default::default()
        },
        None,
        &ctx.cipher,
    )
    .await
    .unwrap();
    add_owner_index(ctx.backend().as_ref(), &ctx.cipher, owner, &uid).await;
    uid
}

async fn make_user(ctx: &AppContext, username: &str, quota_bytes: Option<u64>) -> OwnerRef {
    let uid = account(ctx, username, None).await.uid;
    domain::user::set_storage_quota(ctx, username, quota_bytes, gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    OwnerRef::User(uid)
}

async fn make_group(ctx: &AppContext, name: &str, quota_bytes: Option<u64>) -> OwnerRef {
    domain::group::create(ctx, name, None, Uid::new(), None, gitquarry_i18n::Locale::En)
        .await
        .unwrap()
        .unwrap();
    let (group, etag) = access::get_group(ctx.backend().as_ref(), &ctx.cipher, name)
        .await
        .unwrap();
    let mut group = group.unwrap();
    domain::group::set_storage_quota(&mut group, quota_bytes);
    put_group(ctx.backend().as_ref(), &ctx.cipher, &group, etag.as_deref())
        .await
        .unwrap();
    OwnerRef::Group(group.uid)
}

#[tokio::test]
async fn no_owner_never_triggers_a_quota_check() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    assert!(
        access::check_quota(ctx.backend().as_ref(), &ctx.cipher, None)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn user_with_no_quota_set_is_never_over() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let owner = make_user(&ctx, "alice", None).await;

    seed_owned_repo(&ctx, &owner, u64::MAX / 2, u64::MAX / 2).await;
    assert!(
        access::check_quota(ctx.backend().as_ref(), &ctx.cipher, Some(&owner))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn user_under_their_quota_is_fine_over_it_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let owner = make_user(&ctx, "alice", Some(1_000)).await;

    seed_owned_repo(&ctx, &owner, 400, 100).await;
    assert!(
        access::check_quota(ctx.backend().as_ref(), &ctx.cipher, Some(&owner))
            .await
            .unwrap()
            .is_none()
    );

    seed_owned_repo(&ctx, &owner, 600, 0).await;
    let over = access::check_quota(ctx.backend().as_ref(), &ctx.cipher, Some(&owner))
        .await
        .unwrap();
    assert_eq!(over, Some((1_100, 1_000)));
}

#[tokio::test]
async fn group_owner_is_checked_against_its_own_quota() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let owner = make_group(&ctx, "acme", Some(500)).await;

    seed_owned_repo(&ctx, &owner, 500, 0).await;
    let over = access::check_quota(ctx.backend().as_ref(), &ctx.cipher, Some(&owner))
        .await
        .unwrap();
    assert_eq!(over, Some((500, 500)));
}

#[tokio::test]
async fn a_stale_owner_that_no_longer_resolves_is_treated_as_unlimited() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    // Never created -- `RepoConfig::owner` pointing at a since-deleted user.
    let owner = OwnerRef::User(Uid::new());
    seed_owned_repo(&ctx, &owner, u64::MAX / 2, u64::MAX / 2).await;
    assert!(
        access::check_quota(ctx.backend().as_ref(), &ctx.cipher, Some(&owner))
            .await
            .unwrap()
            .is_none()
    );
}

/// Decision D1 of #510: bytes kept in the release trash stay billed to the
/// owner until they are restored or purged.
#[tokio::test]
async fn release_trash_counts_against_the_owner_until_restored() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let owner = make_user(&ctx, "alice", Some(1_000)).await;
    let uid = seed_owned_repo(&ctx, &owner, 400, 0).await;
    let remote = ctx.remote_for_uid(&uid);
    let release = ReleaseMeta {
        tag: "v1".to_string(),
        assets: vec![AssetMeta {
            filename: "big.bin".to_string(),
            size: 700,
            sha256: "0".repeat(64),
            uploaded_at: String::new(),
            uploaded_by: "alice".to_string(),
            signature: None,
            signature_verified: false,
            object: Some("big-object".to_string()),
        }],
        ..Default::default()
    };
    assert_eq!(remote.put_release(&release, None).await.unwrap(), Cas::Ok);
    let backend = ctx.backend();
    let quota = || access::check_quota(backend.as_ref(), &ctx.cipher, Some(&owner));
    assert_eq!(quota().await.unwrap(), None);

    let cause = TrashCause {
        deleted_by: "mirror:m1",
        reason: "deleted upstream",
        origin: "mirror:m1",
    };
    let id = remote.trash_release("v1", cause).await.unwrap();
    assert_eq!(quota().await.unwrap(), Some((1_100, 1_000)));

    assert_eq!(remote.restore_release(&id).await.unwrap(), Cas::Ok);
    assert_eq!(quota().await.unwrap(), None);
}

/// A restore whose record update was lost leaves the record trashed while the
/// release is live again: its objects are billed as live, not as trash.
#[tokio::test]
async fn a_restore_with_a_lost_record_update_is_not_billed_as_trash() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let owner = make_user(&ctx, "alice", Some(1_000)).await;
    let uid = seed_owned_repo(&ctx, &owner, 400, 0).await;
    let remote = ctx.remote_for_uid(&uid);
    let release = ReleaseMeta {
        tag: "v1".to_string(),
        assets: vec![AssetMeta {
            filename: "big.bin".to_string(),
            size: 700,
            sha256: "0".repeat(64),
            uploaded_at: String::new(),
            uploaded_by: "alice".to_string(),
            signature: None,
            signature_verified: false,
            object: Some("big-object".to_string()),
        }],
        ..Default::default()
    };
    assert_eq!(remote.put_release(&release, None).await.unwrap(), Cas::Ok);
    let cause = TrashCause {
        deleted_by: "alice",
        reason: "cleanup",
        origin: "web",
    };
    remote.trash_release("v1", cause).await.unwrap();
    let backend = ctx.backend();
    let quota = || access::check_quota(backend.as_ref(), &ctx.cipher, Some(&owner));
    assert_eq!(quota().await.unwrap(), Some((1_100, 1_000)));

    assert_eq!(remote.put_release(&release, None).await.unwrap(), Cas::Ok);

    assert_eq!(quota().await.unwrap(), None);
}
