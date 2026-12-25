//! `domain::repo::rename`/`rename_over` and `domain::repo_batch`'s move
//! weigh the moved repo against the destination owner's storage quota.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain;
use gitquarry_core::domain::repo::{self, MoveOverQuota};
use gitquarry_core::domain::repo_batch::{BatchAction, ItemOutcome, apply, plan};
use gitquarry_core::domain::repo_select::Selector;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::settings::{add_owner_index, put_repo_config};
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;

async fn make_user(ctx: &AppContext, username: &str, quota_bytes: Option<u64>) -> OwnerRef {
    let uid = gitquarry_test_support::account(ctx, username, None).await.uid;
    let _ = domain::user::set_storage_quota(ctx, username, quota_bytes, Locale::En)
        .await
        .unwrap();
    OwnerRef::User(uid)
}

async fn repo_of(ctx: &AppContext, name: &str, owner: &OwnerRef, pack_bytes: u64) -> ResolvedRepo {
    let resolved = repo::create(ctx, name, None, Some(owner.clone()), None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let (config, etag) = resolved.remote.get_repo_config().await.unwrap();
    let _ = put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &RepoConfig { pack_bytes, ..config },
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    resolved
}

/// Usage already billed to `owner` without a repo to move around.
async fn seed_usage(ctx: &AppContext, owner: &OwnerRef, pack_bytes: u64) {
    let uid = Uid::new();
    let config = RepoConfig {
        uid: uid.clone(),
        owner: Some(owner.clone()),
        pack_bytes,
        ..Default::default()
    };
    let _ = put_repo_config(ctx.backend().as_ref(), uid.as_str(), &config, None, &ctx.cipher)
        .await
        .unwrap();
    add_owner_index(ctx.backend().as_ref(), &ctx.cipher, owner, &uid).await;
}

async fn move_to(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    from: &str,
    to: &str,
    owner: &OwnerRef,
) -> anyhow::Result<Option<String>> {
    repo::rename(ctx, resolved, from, to, owner.clone(), None, Locale::En).await
}

#[tokio::test]
async fn a_move_that_would_exceed_the_destination_quota_is_refused_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = make_user(&ctx, "alice", None).await;
    let bob = make_user(&ctx, "bob", Some(1000)).await;
    seed_usage(&ctx, &bob, 600).await;
    let resolved = repo_of(&ctx, "alice/proj", &alice, 500).await;

    let err = move_to(&ctx, &resolved, "alice/proj", "bob/proj", &bob)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        gitquarry_i18n::shared::repo::move_over_quota(Locale::En, 500)
    );
    assert!(!err.to_string().contains("1000") && !err.to_string().contains("600"));
    assert!(ctx.resolve_repo("bob/proj").await.unwrap().is_none());
    let (config, etag) = resolved.remote.get_repo_config().await.unwrap();
    assert_eq!(config.full_name, "alice/proj");
    assert_eq!(config.owner, Some(alice));

    let err = repo::rename_over(&ctx, &resolved, "alice/proj", "bob/proj", bob, None, &etag.unwrap())
        .await
        .unwrap_err();
    assert_eq!(MoveOverQuota::of(&err).map(|q| q.repo_bytes), Some(500));
}

#[tokio::test]
async fn a_move_that_fits_the_destination_quota_goes_through() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = make_user(&ctx, "alice", None).await;
    let bob = make_user(&ctx, "bob", Some(1000)).await;
    seed_usage(&ctx, &bob, 600).await;
    let resolved = repo_of(&ctx, "alice/proj", &alice, 400).await;

    let moved = move_to(&ctx, &resolved, "alice/proj", "bob/proj", &bob).await.unwrap();
    assert_eq!(moved.as_deref(), Some("bob/proj"));
    let (config, _etag) = resolved.remote.get_repo_config().await.unwrap();
    assert_eq!(config.owner, Some(bob));
}

#[tokio::test]
async fn a_rename_under_the_same_owner_ignores_the_quota_even_when_over_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = make_user(&ctx, "alice", Some(100)).await;
    let resolved = repo_of(&ctx, "alice/proj", &alice, 500).await;

    let moved = move_to(&ctx, &resolved, "alice/proj", "alice/renamed", &alice)
        .await
        .unwrap();
    assert_eq!(moved.as_deref(), Some("alice/renamed"));
}

#[tokio::test]
async fn a_destination_with_no_quota_takes_any_size() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = make_user(&ctx, "alice", None).await;
    let bob = make_user(&ctx, "bob", None).await;
    seed_usage(&ctx, &bob, u64::MAX / 2).await;
    let resolved = repo_of(&ctx, "alice/proj", &alice, u64::MAX / 2).await;

    let moved = move_to(&ctx, &resolved, "alice/proj", "bob/proj", &bob).await.unwrap();
    assert_eq!(moved.as_deref(), Some("bob/proj"));
}

/// Each move counts the ones before it, so a batch can't slip past the
/// limit by moving repos that fit one at a time.
#[tokio::test]
async fn a_batch_move_stops_at_the_destination_quota() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = make_user(&ctx, "alice", None).await;
    make_user(&ctx, "bob", Some(1000)).await;
    repo_of(&ctx, "alice/a", &alice, 600).await;
    repo_of(&ctx, "alice/b", &alice, 600).await;
    let selector = Selector {
        namespace: Some("alice".into()),
        ..Selector::default()
    };
    let action = BatchAction::Move {
        namespace: "bob".into(),
        drop_grants: false,
    };

    let planned = plan(&ctx, &selector, &action).await.unwrap();
    let report = apply(&ctx, &selector, &action, &planned.digest, "root").await.unwrap();
    let mut outcomes: Vec<_> = report.results.iter().map(|r| r.outcome.clone()).collect();
    outcomes.sort_by_key(|o| *o != ItemOutcome::Applied);
    assert_eq!(outcomes, [ItemOutcome::Applied, ItemOutcome::OverQuota]);
}
