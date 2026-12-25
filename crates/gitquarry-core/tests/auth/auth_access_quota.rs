//! `auth::access::check_quota` — the per-owner storage quota gate — and the
//! usage it sums, `storage::settings::sum_owner_repo_bytes`.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access::{self, put_group};
use gitquarry_core::auth::domain;
use gitquarry_core::domain::repo;
use gitquarry_core::maintenance::repack::pack_stats;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::remote::{AssetMeta, ReleaseMeta, TrashCause};
use gitquarry_core::storage::settings::{add_owner_index, put_repo_config, sum_owner_repo_bytes};
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::{Work, account};

async fn seed_owned_repo(ctx: &AppContext, owner: &OwnerRef, pack_bytes: u64, lfs_bytes: u64) -> Uid {
    let uid = Uid::new();
    let _ = put_repo_config(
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
    let _ = domain::user::set_storage_quota(ctx, username, quota_bytes, gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    OwnerRef::User(uid)
}

async fn make_group(ctx: &AppContext, name: &str, quota_bytes: Option<u64>) -> OwnerRef {
    let _ = domain::group::create(ctx, name, None, Uid::new(), None, gitquarry_i18n::Locale::En)
        .await
        .unwrap()
        .unwrap();
    let (group, etag) = access::get_group(ctx.backend().as_ref(), &ctx.cipher, name)
        .await
        .unwrap();
    let mut group = group.unwrap();
    domain::group::set_storage_quota(&mut group, quota_bytes);
    let _ = put_group(ctx.backend().as_ref(), &ctx.cipher, &group, etag.as_deref())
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

fn release_with_asset(tag: &str, size: u64) -> ReleaseMeta {
    ReleaseMeta {
        tag: tag.to_string(),
        assets: vec![AssetMeta {
            filename: "big.bin".to_string(),
            size,
            sha256: "0".repeat(64),
            uploaded_at: String::new(),
            uploaded_by: "alice".to_string(),
            signature: None,
            signature_verified: false,
            object: Some(format!("{tag}-object")),
        }],
        ..Default::default()
    }
}

fn cause() -> TrashCause<'static> {
    TrashCause {
        deleted_by: "alice",
        reason: "cleanup",
        origin: "web",
    }
}

#[tokio::test]
async fn live_release_assets_count_against_the_owner() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let owner = make_user(&ctx, "alice", Some(1_000)).await;
    let uid = seed_owned_repo(&ctx, &owner, 400, 0).await;
    let remote = ctx.remote_for_uid(&uid);
    let backend = ctx.backend();
    assert_eq!(
        sum_owner_repo_bytes(backend.as_ref(), &ctx.cipher, &owner)
            .await
            .unwrap(),
        400
    );

    let release = release_with_asset("v1", 700);
    assert_eq!(remote.put_release(&release, None).await.unwrap(), Cas::Ok);
    assert_eq!(
        sum_owner_repo_bytes(backend.as_ref(), &ctx.cipher, &owner)
            .await
            .unwrap(),
        1_100
    );
    assert_eq!(
        access::check_quota(backend.as_ref(), &ctx.cipher, Some(&owner))
            .await
            .unwrap(),
        Some((1_100, 1_000))
    );

    remote.delete_release("v1").await.unwrap();
    assert_eq!(
        sum_owner_repo_bytes(backend.as_ref(), &ctx.cipher, &owner)
            .await
            .unwrap(),
        400
    );
}

/// Decision D1 of #510: bytes kept in the release trash stay billed to the
/// owner until they are purged, so trashing and restoring move them without
/// changing the total.
#[tokio::test]
async fn release_trash_stays_billed_until_purged() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let owner = make_user(&ctx, "alice", Some(1_000)).await;
    let uid = seed_owned_repo(&ctx, &owner, 400, 0).await;
    let remote = ctx.remote_for_uid(&uid);
    for tag in ["v1", "v2"] {
        assert_eq!(
            remote.put_release(&release_with_asset(tag, 300), None).await.unwrap(),
            Cas::Ok
        );
    }
    let backend = ctx.backend();
    let used = || sum_owner_repo_bytes(backend.as_ref(), &ctx.cipher, &owner);
    assert_eq!(used().await.unwrap(), 1_000);

    let release = remote.trash_release("v1", cause()).await.unwrap();
    let asset = remote.trash_asset("v2", "big.bin", cause()).await.unwrap();
    assert_eq!(used().await.unwrap(), 1_000);

    assert_eq!(remote.restore_release(&release).await.unwrap(), Cas::Ok);
    assert_eq!(used().await.unwrap(), 1_000);

    remote.purge_trashed(&asset).await.unwrap();
    assert_eq!(used().await.unwrap(), 700);
}

/// A restore whose record update was lost leaves the record trashed while the
/// release is live again: its objects are billed once, as live.
#[tokio::test]
async fn a_restore_with_a_lost_record_update_is_billed_once() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let owner = make_user(&ctx, "alice", Some(1_000)).await;
    let uid = seed_owned_repo(&ctx, &owner, 200, 0).await;
    let remote = ctx.remote_for_uid(&uid);
    let release = release_with_asset("v1", 700);
    assert_eq!(remote.put_release(&release, None).await.unwrap(), Cas::Ok);
    remote.trash_release("v1", cause()).await.unwrap();
    let backend = ctx.backend();
    let used = || sum_owner_repo_bytes(backend.as_ref(), &ctx.cipher, &owner);
    assert_eq!(used().await.unwrap(), 900);

    assert_eq!(remote.put_release(&release, None).await.unwrap(), Cas::Ok);

    assert_eq!(used().await.unwrap(), 900);
}

/// The counters go with `config.json`; the objects they counted don't.
#[tokio::test]
async fn a_repo_that_lost_its_config_stays_billed_for_what_the_bucket_holds() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let owner = make_user(&ctx, "alice", Some(1_000)).await;
    let created = repo::create(&ctx, "alice/proj", None, Some(owner.clone()), None, Visibility::Private).await;
    let repo = created.unwrap().unwrap();
    let work = Work::new().await;
    work.commit(&[("f.txt", "hello\n")], "first").await;
    work.push(&repo, "refs/heads/main").await;
    let lfs = dir.path().join("object");
    std::fs::write(&lfs, vec![0; 5_000]).unwrap();
    repo.remote.upload_lfs_object(&"a".repeat(64), &lfs).await.unwrap();
    let release = release_with_asset("v1", 700);
    assert_eq!(repo.remote.put_release(&release, None).await.unwrap(), Cas::Ok);

    let backend = ctx.backend();
    let config = format!("repos/{}/.conf/config.json", repo.uid);
    let _ = backend.delete(&config).await.unwrap();

    let packs = pack_stats(backend.as_ref(), &repo.uid).await.unwrap().bytes;
    assert!(packs > 0);
    let used = packs + 5_000 + 700;
    assert_eq!(
        sum_owner_repo_bytes(backend.as_ref(), &ctx.cipher, &owner)
            .await
            .unwrap(),
        used
    );
    assert_eq!(
        access::check_quota(backend.as_ref(), &ctx.cipher, Some(&owner))
            .await
            .unwrap(),
        Some((used, 1_000))
    );
}
