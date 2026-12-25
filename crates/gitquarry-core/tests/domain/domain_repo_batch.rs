//! `domain::repo_batch`: bulk plan/apply over a repo selection, refused
//! whole when the bucket moved since the plan, CAS per repo otherwise.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::repo::{self, ConfPatch};
use gitquarry_core::domain::repo_batch::{BatchAction, BatchError, ItemOutcome, SkipReason, apply, plan};
use gitquarry_core::domain::repo_select::Selector;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_test_support::undeletable::refusing_deletes;

async fn create(ctx: &AppContext, name: &str) -> ResolvedRepo {
    repo::create(ctx, name, None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap()
}

async fn config(ctx: &AppContext, name: &str) -> (RepoConfig, Option<String>) {
    let resolved = ctx.resolve_repo(name).await.unwrap().unwrap();
    resolved.remote.get_repo_config().await.unwrap()
}

fn in_namespace(ns: &str) -> Selector {
    Selector {
        namespace: Some(ns.into()),
        ..Selector::default()
    }
}

async fn archive(ctx: &AppContext, resolved: &ResolvedRepo) {
    let patch = ConfPatch {
        description: None,
        owner: None,
        visibility: Visibility::Public,
        archived: true,
        is_template: false,
    };
    let _ = repo::set_conf(ctx, resolved, patch).await.unwrap();
}

#[tokio::test]
async fn plan_writes_nothing_and_its_digest_is_stable_and_action_bound() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    create(&ctx, "t/a").await;
    let done = create(&ctx, "t/b").await;
    archive(&ctx, &done).await;
    let gone = create(&ctx, "t/c").await;
    repo::delete(&ctx, &gone, "t/c").await.unwrap();
    let before = config(&ctx, "t/a").await.1;

    let first = plan(&ctx, &in_namespace("t"), &BatchAction::Archive).await.unwrap();
    let again = plan(&ctx, &in_namespace("t"), &BatchAction::Archive).await.unwrap();

    assert_eq!(first.digest, again.digest);
    assert_eq!(first.digest.len(), 64);
    let names: Vec<_> = first.items.iter().map(|i| i.full_name.as_str()).collect();
    assert_eq!(names, ["t/a"]);
    let mut skipped: Vec<_> = first.skipped.iter().map(|s| (s.full_name.as_str(), s.reason)).collect();
    skipped.sort_by_key(|(name, _)| *name);
    assert_eq!(
        skipped,
        [("t/b", SkipReason::AlreadyDone), ("t/c", SkipReason::Deleted)]
    );
    assert_eq!(config(&ctx, "t/a").await.1, before);

    let public = plan(
        &ctx,
        &in_namespace("t"),
        &BatchAction::SetVisibility(Visibility::Private),
    )
    .await
    .unwrap();
    let limited = plan(
        &ctx,
        &in_namespace("t"),
        &BatchAction::SetVisibility(Visibility::Limited),
    )
    .await
    .unwrap();
    assert_ne!(public.digest, limited.digest);
}

#[tokio::test]
async fn apply_with_the_confirmed_digest_writes_and_audits_each_repo() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    create(&ctx, "t/a").await;
    create(&ctx, "t/b").await;
    let action = BatchAction::SetVisibility(Visibility::Private);
    let planned = plan(&ctx, &in_namespace("t"), &action).await.unwrap();

    let report = apply(&ctx, &in_namespace("t"), &action, &planned.digest, "root")
        .await
        .unwrap();

    assert!(report.results.iter().all(|r| r.outcome == ItemOutcome::Applied));
    assert_eq!(report.results.len(), 2);
    for name in ["t/a", "t/b"] {
        assert_eq!(config(&ctx, name).await.0.visibility, Visibility::Private);
    }
    let entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    let batch: Vec<_> = entries
        .iter()
        .filter(|e| e.action == "repo.batch.set_visibility")
        .collect();
    assert_eq!(batch.len(), 2);
    assert!(batch.iter().all(|e| e.actor == "root"
        && e.detail.as_deref() == Some(&format!("plan={} visibility=private", planned.digest)[..])));
}

#[tokio::test]
async fn apply_refuses_a_wrong_digest_or_a_bucket_that_moved_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    create(&ctx, "t/a").await;
    let edited = create(&ctx, "t/b").await;
    let planned = plan(&ctx, &in_namespace("t"), &BatchAction::SoftDelete).await.unwrap();

    let forged = apply(
        &ctx,
        &in_namespace("t"),
        &BatchAction::SoftDelete,
        &"0".repeat(64),
        "root",
    )
    .await;
    assert!(matches!(forged, Err(BatchError::DigestMismatch { .. })));

    let patch = ConfPatch {
        description: Some("edited after the plan".into()),
        owner: None,
        visibility: Visibility::Public,
        archived: false,
        is_template: false,
    };
    let _ = repo::set_conf(&ctx, &edited, patch).await.unwrap();
    let stale = apply(
        &ctx,
        &in_namespace("t"),
        &BatchAction::SoftDelete,
        &planned.digest,
        "root",
    )
    .await;
    assert!(matches!(stale, Err(BatchError::DigestMismatch { .. })));

    for name in ["t/a", "t/b"] {
        assert_eq!(config(&ctx, name).await.0.deleted_at, None);
    }
}

#[tokio::test]
async fn soft_delete_then_restore_round_trips_through_batches() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    create(&ctx, "t/a").await;
    create(&ctx, "t/b").await;

    let deleting = plan(&ctx, &in_namespace("t"), &BatchAction::SoftDelete).await.unwrap();
    apply(
        &ctx,
        &in_namespace("t"),
        &BatchAction::SoftDelete,
        &deleting.digest,
        "root",
    )
    .await
    .unwrap();
    assert!(config(&ctx, "t/a").await.0.deleted_at.is_some());

    let restoring = plan(&ctx, &in_namespace("t"), &BatchAction::Restore).await.unwrap();
    assert_eq!(restoring.items.len(), 2);
    let report = apply(
        &ctx,
        &in_namespace("t"),
        &BatchAction::Restore,
        &restoring.digest,
        "root",
    )
    .await
    .unwrap();
    assert!(report.results.iter().all(|r| r.outcome == ItemOutcome::Applied));
    assert_eq!(config(&ctx, "t/b").await.0.deleted_at, None);
}

#[tokio::test]
async fn move_relocates_under_the_namespace_owner_and_skips_taken_names() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let dest = gitquarry_test_support::account(&ctx, "dest", None).await;
    create(&ctx, "old/api").await;
    create(&ctx, "old/web").await;
    create(&ctx, "dest/web").await;
    let action = BatchAction::Move {
        namespace: "dest".into(),
        drop_grants: false,
    };

    let planned = plan(&ctx, &in_namespace("old"), &action).await.unwrap();
    assert_eq!(planned.items.len(), 1);
    assert_eq!(planned.items[0].target_full_name.as_deref(), Some("dest/api"));
    assert_eq!(planned.skipped[0].reason, SkipReason::TargetTaken);

    let report = apply(&ctx, &in_namespace("old"), &action, &planned.digest, "root")
        .await
        .unwrap();
    assert_eq!(report.results[0].outcome, ItemOutcome::Applied);
    assert!(ctx.resolve_repo("old/api").await.unwrap().is_none());
    let (moved, _) = config(&ctx, "dest/api").await;
    assert_eq!(moved.full_name, "dest/api");
    assert_eq!(moved.owner, Some(OwnerRef::User(dest.uid)));

    let nowhere = plan(
        &ctx,
        &in_namespace("old"),
        &BatchAction::Move {
            namespace: "nobody".into(),
            drop_grants: false,
        },
    )
    .await;
    assert!(matches!(nowhere, Err(BatchError::NamespaceNotFound(_))));
}

#[tokio::test]
async fn per_repo_cas_writes_refuse_a_stale_etag_and_leave_the_indexes_alone() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = create(&ctx, "t/a").await;
    let (stale, stale_etag) = resolved.remote.get_repo_config().await.unwrap();
    archive(&ctx, &resolved).await;

    let cas = repo::delete_over(&ctx, &resolved, stale.clone(), stale_etag.as_deref().unwrap())
        .await
        .unwrap();
    assert_eq!(cas, Cas::Conflict);
    assert_eq!(config(&ctx, "t/a").await.0.deleted_at, None);
    let deleted = Selector {
        deleted: Some(true),
        ..Selector::default()
    };
    assert!(
        plan(&ctx, &deleted, &BatchAction::Restore)
            .await
            .unwrap()
            .items
            .is_empty()
    );

    let owner = gitquarry_test_support::account(&ctx, "dest", None).await;
    let moved = repo::rename_over(
        &ctx,
        &resolved,
        "t/a",
        "dest/a",
        OwnerRef::User(owner.uid),
        None,
        stale_etag.as_deref().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(moved, Some(Cas::Conflict));
    assert!(ctx.resolve_repo("dest/a").await.unwrap().is_none());
    assert!(ctx.resolve_repo("t/a").await.unwrap().is_some());
}

#[tokio::test]
async fn a_move_that_keeps_the_old_name_taken_is_audited_too() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    gitquarry_test_support::account(&ctx, "dest", None).await;
    create(&ctx, "old/api").await;
    let ctx = refusing_deletes(ctx, ".conf/index/repo-name/");
    let action = BatchAction::Move {
        namespace: "dest".into(),
        drop_grants: false,
    };
    let planned = plan(&ctx, &in_namespace("old"), &action).await.unwrap();

    let report = apply(&ctx, &in_namespace("old"), &action, &planned.digest, "root")
        .await
        .unwrap();

    let ItemOutcome::Failed(reason) = &report.results[0].outcome else {
        panic!("{:?}", report.results[0]);
    };
    assert!(reason.contains("old/api couldn't be released"), "{reason}");
    assert_eq!(config(&ctx, "dest/api").await.0.full_name, "dest/api");
    let entries = audit::list_recent(&ctx.backend(), &ctx.cipher).await.unwrap();
    let entry = entries.iter().find(|entry| entry.action == "repo.batch.move").unwrap();
    assert_eq!((entry.actor.as_str(), entry.target.as_str()), ("root", "old/api"));
    let detail = format!("plan={} to=dest/api; old name not released: old/api", planned.digest);
    assert_eq!(entry.detail.as_deref(), Some(detail.as_str()));
}
