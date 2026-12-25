//! `domain::repo_batch` on the permissions users are given on a repo itself:
//! granting and revoking over a selection, and a move that drops them.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::domain::repo_batch::{
    ApplyReport, BatchAction, BatchError, ItemOutcome, Plan, SkipReason, apply, plan,
};
use gitquarry_core::domain::repo_select::Selector;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{account, ctx};
use std::sync::Arc;

struct Lab {
    dir: tempfile::TempDir,
    ctx: AppContext,
    api: Uid,
    web: Uid,
}

impl Lab {
    /// `old/api` and `old/web`, the accounts `rita`, `dev` and `dest`.
    async fn new() -> Lab {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        for name in ["rita", "dev", "dest"] {
            account(&ctx, name, None).await;
        }
        let api = create(&ctx, "old/api").await;
        let web = create(&ctx, "old/web").await;
        Lab { dir, ctx, api, web }
    }

    async fn plan(&self, action: &BatchAction) -> Plan {
        plan(&self.ctx, &in_namespace("old"), action).await.unwrap()
    }

    /// Plans `action` over `namespace` and applies that plan on `ctx`.
    async fn run_on(&self, ctx: &AppContext, namespace: &str, action: &BatchAction) -> ApplyReport {
        let selector = in_namespace(namespace);
        let planned = plan(ctx, &selector, action).await.unwrap();
        apply(ctx, &selector, action, &planned.digest, "root").await.unwrap()
    }

    async fn run(&self, action: &BatchAction) -> ApplyReport {
        self.run_on(&self.ctx, "old", action).await
    }

    async fn give(&self, repo_uid: &Uid, username: &str, permission: Permission) {
        let _ = repo::set_permission(&self.ctx, repo_uid, username, Some(permission), Locale::En)
            .await
            .unwrap();
    }

    /// What `username` was given on the repo itself.
    async fn held(&self, username: &str, repo_uid: &Uid) -> Option<Permission> {
        let (user, _etag) = access::get_user(self.ctx.backend.as_ref(), &self.ctx.cipher, username)
            .await
            .unwrap();
        user.unwrap().repos.get(repo_uid).copied()
    }

    async fn indexed(&self, repo_uid: &Uid) -> usize {
        access::list_repo_permission_uids(self.ctx.backend.as_ref(), repo_uid)
            .await
            .unwrap()
            .len()
    }

    async fn audited(&self, action: &str) -> Vec<String> {
        let trail = audit::list_recent(&self.ctx.backend(), &self.ctx.cipher).await;
        trail
            .unwrap()
            .into_iter()
            .filter(|entry| entry.action == action)
            .map(|entry| format!("{} {}", entry.target, entry.detail.unwrap_or_default()))
            .collect()
    }
}

async fn create(ctx: &AppContext, name: &str) -> Uid {
    repo::create(ctx, name, None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
        .uid
}

fn in_namespace(ns: &str) -> Selector {
    Selector {
        namespace: Some(ns.into()),
        ..Selector::default()
    }
}

fn grant(username: &str, permission: Permission) -> BatchAction {
    BatchAction::Grant {
        username: username.into(),
        permission,
    }
}

fn move_to_dest(drop_grants: bool) -> BatchAction {
    BatchAction::Move {
        namespace: "dest".into(),
        drop_grants,
    }
}

fn outcomes(report: &ApplyReport) -> Vec<&ItemOutcome> {
    report.results.iter().map(|r| &r.outcome).collect()
}

#[tokio::test]
async fn grant_gives_the_permission_on_every_repo_selected() {
    let lab = Lab::new().await;
    lab.give(&lab.api, "rita", Permission::Reporter).await;
    lab.give(&lab.web, "rita", Permission::Developer).await;
    let action = grant("rita", Permission::Developer);

    let planned = lab.plan(&action).await;
    let names: Vec<_> = planned.items.iter().map(|i| i.full_name.as_str()).collect();
    assert_eq!(names, ["old/api"], "only the repo where it changes something");
    assert_eq!(planned.skipped[0].reason, SkipReason::AlreadyDone);
    assert_eq!(
        lab.held("rita", &lab.api).await,
        Some(Permission::Reporter),
        "a plan wrote"
    );

    let report = lab.run(&action).await;

    assert_eq!(outcomes(&report), [&ItemOutcome::Applied]);
    assert_eq!(lab.held("rita", &lab.api).await, Some(Permission::Developer));
    assert_eq!(lab.held("rita", &lab.web).await, Some(Permission::Developer));
    assert_eq!(lab.held("dev", &lab.api).await, None);
    let audited = lab.audited("repo.batch.grant").await;
    assert_eq!(audited.len(), 1, "{audited:?}");
    assert!(audited[0].starts_with("old/api plan="), "{audited:?}");
    assert!(audited[0].ends_with(" user=rita permission=developer"), "{audited:?}");
    assert!(lab.plan(&action).await.items.is_empty(), "nothing is left to grant");
}

#[tokio::test]
async fn revoke_takes_the_grant_away_and_leaves_everyone_elses() {
    let lab = Lab::new().await;
    lab.give(&lab.api, "rita", Permission::Maintainer).await;
    lab.give(&lab.api, "dev", Permission::Developer).await;
    let action = BatchAction::Revoke {
        username: "rita".into(),
    };

    let report = lab.run(&action).await;

    assert_eq!(outcomes(&report), [&ItemOutcome::Applied]);
    assert_eq!(report.skipped[0].reason, SkipReason::AlreadyDone, "old/web had none");
    assert_eq!(lab.held("rita", &lab.api).await, None);
    assert_eq!(lab.held("dev", &lab.api).await, Some(Permission::Developer));
    assert_eq!(lab.indexed(&lab.api).await, 1);
    assert_eq!(lab.audited("repo.batch.revoke").await.len(), 1);
}

#[tokio::test]
async fn a_grant_to_nobody_or_on_a_deleted_repo_is_refused() {
    let lab = Lab::new().await;
    let nobody = plan(&lab.ctx, &in_namespace("old"), &grant("ghost", Permission::Reporter)).await;
    assert!(matches!(nobody, Err(BatchError::UserNotFound(name)) if name == "ghost"));

    let gone = lab.ctx.resolve_repo("old/api").await.unwrap().unwrap();
    repo::delete(&lab.ctx, &gone, "old/api").await.unwrap();
    let planned = lab.plan(&grant("rita", Permission::Reporter)).await;
    let names: Vec<_> = planned.items.iter().map(|i| i.full_name.as_str()).collect();
    assert_eq!(names, ["old/web"]);
    assert_eq!(planned.skipped[0].reason, SkipReason::Deleted);
}

#[tokio::test]
async fn the_digest_names_the_user_and_the_permission() {
    let lab = Lab::new().await;
    let developer = lab.plan(&grant("rita", Permission::Developer)).await.digest;

    let as_owner = lab.plan(&grant("rita", Permission::Owner)).await.digest;
    let to_dev = lab.plan(&grant("dev", Permission::Developer)).await.digest;
    assert_ne!(developer, as_owner);
    assert_ne!(developer, to_dev);

    let refused = apply(
        &lab.ctx,
        &in_namespace("old"),
        &grant("rita", Permission::Owner),
        &developer,
        "root",
    )
    .await;
    assert!(matches!(refused, Err(BatchError::DigestMismatch { .. })));
    assert_eq!(lab.held("rita", &lab.api).await, None);
}

#[test]
fn only_granting_owner_is_for_admins_alone() {
    assert!(grant("rita", Permission::Owner).admin_only());
    assert!(!grant("rita", Permission::Maintainer).admin_only());
    assert!(!move_to_dest(true).admin_only());
    let revoke = BatchAction::Revoke {
        username: "rita".into(),
    };
    assert!(!revoke.admin_only());
}

#[tokio::test]
async fn a_move_keeps_the_grants_unless_told_to_drop_them() {
    let lab = Lab::new().await;
    lab.give(&lab.api, "rita", Permission::Developer).await;

    let planned = lab.plan(&move_to_dest(false)).await;
    assert!(planned.items.iter().all(|item| item.drops_grants_of.is_empty()));
    lab.run(&move_to_dest(false)).await;

    assert!(lab.ctx.resolve_repo("dest/api").await.unwrap().is_some());
    assert_eq!(lab.held("rita", &lab.api).await, Some(Permission::Developer));
}

#[tokio::test]
async fn a_move_that_drops_the_grants_removes_every_one_of_the_repos_it_moved() {
    let lab = Lab::new().await;
    lab.give(&lab.api, "rita", Permission::Developer).await;
    lab.give(&lab.api, "dev", Permission::Maintainer).await;
    lab.give(&lab.web, "rita", Permission::Reporter).await;
    let kept = create(&lab.ctx, "other/lib").await;
    lab.give(&kept, "rita", Permission::Owner).await;
    // The plan must show whose access goes, and the digest must cover it.
    let keeping = lab.plan(&move_to_dest(false)).await.digest;

    let planned = lab.plan(&move_to_dest(true)).await;
    assert_ne!(planned.digest, keeping);
    // Items come in uid order, which is random.
    let mut drops: Vec<_> = planned
        .items
        .iter()
        .map(|i| format!("{} {}", i.full_name, i.drops_grants_of.join(",")))
        .collect();
    drops.sort_unstable();
    assert_eq!(drops, ["old/api dev,rita", "old/web rita"]);
    assert_eq!(
        lab.held("rita", &lab.api).await,
        Some(Permission::Developer),
        "a plan wrote"
    );

    let report = lab.run(&move_to_dest(true)).await;

    assert_eq!(outcomes(&report), [&ItemOutcome::Applied, &ItemOutcome::Applied]);
    assert!(lab.ctx.resolve_repo("dest/api").await.unwrap().is_some());
    for (user, repo_uid) in [("rita", &lab.api), ("dev", &lab.api), ("rita", &lab.web)] {
        assert_eq!(lab.held(user, repo_uid).await, None, "{user}");
    }
    assert_eq!(lab.indexed(&lab.api).await, 0);
    assert_eq!(
        lab.held("rita", &kept).await,
        Some(Permission::Owner),
        "a repo not moved"
    );
    let audited = lab.audited("repo.batch.move").await;
    assert!(
        audited
            .iter()
            .any(|entry| entry.ends_with(" grants=dropped to=dest/api")),
        "{audited:?}"
    );
}

/// The index of who holds a grant is best-effort: a grant it misses must go too.
#[tokio::test]
async fn a_grant_the_permission_index_missed_is_dropped_too() {
    let lab = Lab::new().await;
    lab.give(&lab.api, "rita", Permission::Developer).await;
    access::clear_repo_permission_index(lab.ctx.backend.as_ref(), &lab.ctx.cipher, &lab.api)
        .await
        .unwrap();

    lab.run(&move_to_dest(true)).await;

    assert_eq!(lab.held("rita", &lab.api).await, None);
}

/// A user whose record can't be read may hold a grant that would outlive the
/// move, so nothing moves and whoever planned it learns whose record it is.
#[tokio::test]
async fn a_move_that_drops_the_grants_is_refused_while_a_user_record_cant_be_read() {
    let lab = Lab::new().await;
    lab.give(&lab.api, "rita", Permission::Developer).await;
    let planned = lab.plan(&move_to_dest(true)).await;
    let key = ".conf/users/rita.json";
    let (_, etag) = lab.ctx.backend.get(key).await.unwrap();
    let written = lab.ctx.backend.put_cas(key, b"garbage".to_vec(), etag.as_deref()).await;
    assert_eq!(written.unwrap(), Cas::Ok);

    let selector = in_namespace("old");
    let unplanned = plan(&lab.ctx, &selector, &move_to_dest(true)).await;
    let refused = apply(&lab.ctx, &selector, &move_to_dest(true), &planned.digest, "root").await;

    let Err(BatchError::Storage(why)) = unplanned else {
        panic!("planned without rita: {unplanned:?}");
    };
    assert!(format!("{why:#}").contains("rita"), "{why:#}");
    assert!(matches!(refused, Err(BatchError::Storage(_))), "{refused:?}");
    assert!(lab.ctx.resolve_repo("old/api").await.unwrap().is_some());
}

/// The plan that was reviewed said where the repo goes and whose grants go
/// with it: once that isn't what would happen, nothing does.
#[tokio::test]
async fn a_move_that_no_longer_matches_its_plan_drops_no_grant() {
    let lab = Lab::new().await;
    lab.give(&lab.api, "rita", Permission::Developer).await;
    let selector = in_namespace("old");
    let planned = lab.plan(&move_to_dest(true)).await;
    lab.give(&lab.api, "dev", Permission::Reporter).await;

    let report = apply(&lab.ctx, &selector, &move_to_dest(true), &planned.digest, "root").await;

    assert!(matches!(report, Err(BatchError::DigestMismatch { .. })));
    assert_eq!(lab.held("rita", &lab.api).await, Some(Permission::Developer));
    assert!(lab.ctx.resolve_repo("old/api").await.unwrap().is_some());
}

/// A batch that moved a repo and stopped before its grants went: the same
/// command plans the repo again, with nothing to move.
#[tokio::test]
async fn grants_left_by_an_unfinished_batch_are_dropped_by_planning_again() {
    let lab = Lab::new().await;
    lab.give(&lab.api, "rita", Permission::Developer).await;
    // What a move without the flag, or one that died after its write, leaves.
    lab.run(&move_to_dest(false)).await;
    assert_eq!(lab.held("rita", &lab.api).await, Some(Permission::Developer));

    let selector = in_namespace("dest");
    let planned = plan(&lab.ctx, &selector, &move_to_dest(true)).await.unwrap();
    assert_eq!(planned.items.len(), 1);
    assert_eq!(planned.items[0].target_full_name, None);
    assert_eq!(planned.items[0].drops_grants_of, ["rita"]);
    assert_eq!(planned.skipped.len(), 1, "dest/web has no grant left");

    let report = lab.run_on(&lab.ctx, "dest", &move_to_dest(true)).await;

    assert_eq!(outcomes(&report), [&ItemOutcome::Applied]);
    assert_eq!(lab.held("rita", &lab.api).await, None);
    assert!(lab.ctx.resolve_repo("dest/api").await.unwrap().is_some());
    let audited = lab.audited("repo.batch.move").await;
    assert!(
        audited.iter().any(|entry| entry.ends_with(" grants=dropped")),
        "{audited:?}"
    );
}

/// The repo did move, so the move is audited, and the report says that its
/// grants are still there.
#[tokio::test]
async fn a_move_whose_grants_couldnt_be_dropped_is_reported_and_audited() {
    let lab = Lab::new().await;
    lab.give(&lab.api, "rita", Permission::Developer).await;
    let stuck = AppContext {
        backend: Undeletable::contested(Arc::clone(&lab.ctx.backend), ".conf/users/"),
        ..ctx(&lab.dir.path().join("stuck"))
    };

    let report = lab.run_on(&stuck, "old", &move_to_dest(true)).await;

    let api = report.results.iter().find(|r| r.full_name == "old/api").unwrap();
    let ItemOutcome::Failed(why) = &api.outcome else {
        panic!("reported as {:?}", api.outcome);
    };
    assert!(why.contains("not every grant on it could be removed"), "{why}");
    assert!(lab.ctx.resolve_repo("dest/api").await.unwrap().is_some());
    assert_eq!(lab.held("rita", &lab.api).await, Some(Permission::Developer));
    let audited = lab.audited("repo.batch.move").await;
    assert!(
        audited.iter().any(|entry| entry.ends_with(" grants=left to=dest/api")),
        "{audited:?}"
    );
}
