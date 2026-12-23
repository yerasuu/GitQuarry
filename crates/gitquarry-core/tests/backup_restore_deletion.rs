//! A backup taken while a repo was soft-deleted must not hand the repo to the
//! deleted-repo sweep once it is restored, or once its replica is served.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::backup::deletion::DeletionOutcome;
use gitquarry_core::backup::report::{BackupRun, Outcome, Trigger};
use gitquarry_core::backup::{schedule, snapshot};
use gitquarry_core::domain::repo;
use gitquarry_core::mirror::deleted_repo_sweep;
use gitquarry_core::storage::entities::{RepoConfig, ServerSettings, Visibility};
use gitquarry_core::storage::settings;
use gitquarry_test_support::{backend, ctx};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const EXPIRED: u64 = repo::DELETE_GRACE_SECS + 100;

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

async fn config(ctx: &AppContext, repo: &ResolvedRepo) -> (RepoConfig, Option<String>) {
    settings::get_repo_config(ctx.backend().as_ref(), repo.uid.as_str(), &ctx.cipher)
        .await
        .unwrap()
}

async fn has_config(ctx: &AppContext, repo: &ResolvedRepo) -> bool {
    settings::find_repo_config(ctx.backend().as_ref(), repo.uid.as_str(), &ctx.cipher)
        .await
        .unwrap()
        .is_some()
}

/// `name`, deleted `EXPIRED` seconds ago with a purge under way. No public
/// call backdates a deletion, so the config is written directly.
async fn long_deleted(ctx: &AppContext, name: &str) -> ResolvedRepo {
    let repo = repo::create(ctx, name, None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    repo::delete(ctx, &repo, name).await.unwrap();
    let (current, etag) = config(ctx, &repo).await;
    let backdated = RepoConfig {
        deleted_at: Some(now_secs() - EXPIRED),
        purge_started_at: Some(now_secs() - 50),
        ..current
    };
    settings::put_repo_config(
        ctx.backend().as_ref(),
        repo.uid.as_str(),
        &backdated,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    repo
}

async fn capture(ctx: &AppContext) {
    let mut run = BackupRun::starting("self", Trigger::Cli);
    snapshot::capture(
        &ctx.backend(),
        &ctx.cipher,
        &ctx.backend(),
        &ctx.cipher,
        "snap1",
        &snapshot::DEFAULT_CLASSES,
        2,
        &mut run,
    )
    .await
    .unwrap();
}

async fn restore(ctx: &AppContext, dry_run: bool) -> snapshot::RestoreReport {
    let report = snapshot::restore(
        &ctx.backend(),
        &ctx.cipher,
        ctx.backend().as_ref(),
        &ctx.cipher,
        "snap1",
        dry_run,
    )
    .await
    .unwrap();
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    report
}

/// Runs the sweep until it has purged a repo planted for it, which it
/// reaches in the same pass as every other one.
async fn sweep(ctx: AppContext) -> Arc<AppContext> {
    let ctx = Arc::new(ctx);
    let planted = long_deleted(&ctx, "sweep/planted").await;
    let sweep = tokio::spawn(deleted_repo_sweep::run_periodic_sweep(Arc::clone(&ctx)));
    tokio::time::timeout(Duration::from_secs(10), async {
        while has_config(&ctx, &planted).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The index is walked in uid order, so the rest may still follow.
        tokio::time::sleep(Duration::from_millis(500)).await;
    })
    .await
    .expect("the sweep never ran");
    sweep.abort();
    ctx
}

#[tokio::test]
async fn a_live_repo_survives_a_snapshot_taken_while_it_was_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    let repo = long_deleted(&ctx, "team/proj").await;
    capture(&ctx).await;
    let (deleted, etag) = config(&ctx, &repo).await;
    let undeleted = RepoConfig {
        purge_started_at: None,
        ..deleted
    };
    settings::put_repo_config(
        ctx.backend().as_ref(),
        repo.uid.as_str(),
        &undeleted,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    repo::restore(&ctx, &repo).await.unwrap();

    let before = config(&ctx, &repo).await;
    for dry_run in [true, false] {
        let report = restore(&ctx, dry_run).await;
        assert_eq!(report.deletions.len(), 1, "{:?}", report.deletions);
        assert_eq!(report.deletions[0].uid, repo.uid);
        assert_eq!(report.deletions[0].name, "team/proj");
        assert_eq!(report.deletions[0].outcome, DeletionOutcome::KeptLive);
        if dry_run {
            assert_eq!(config(&ctx, &repo).await.1, before.1, "a dry run wrote the config");
        }
    }

    let restored = config(&ctx, &repo).await.0;
    assert_eq!((restored.deleted_at, restored.purge_started_at), (None, None));
    let ctx = sweep(ctx).await;
    assert!(has_config(&ctx, &repo).await, "the sweep purged a live repo");
}

#[tokio::test]
async fn a_repo_restored_as_deleted_gets_its_whole_grace_window_again() {
    for purged in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let repo = long_deleted(&ctx, "team/proj").await;
        capture(&ctx).await;
        if purged {
            repo::purge(&ctx, &repo, "team/proj").await.unwrap();
        }

        let report = restore(&ctx, false).await;
        assert_eq!(report.deletions[0].outcome, DeletionOutcome::GraceRestarted);

        let restored = config(&ctx, &repo).await.0;
        assert!(
            restored.deleted_at.is_some_and(|at| at + 60 > now_secs()),
            "purged {purged}: {:?}",
            restored.deleted_at
        );
        assert_eq!(restored.purge_started_at, None, "purged {purged}");
        assert_eq!(
            settings::list_deleted_repo_uids(ctx.backend().as_ref()).await.unwrap(),
            std::slice::from_ref(&repo.uid),
            "the sweep has to find it once its grace is over"
        );
        let ctx = sweep(ctx).await;
        assert!(has_config(&ctx, &repo).await, "purged {purged}");
        repo::restore(&ctx, &repo).await.unwrap();
    }
}

#[tokio::test]
async fn a_replica_put_in_service_keeps_the_repos_purged_from_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let live = ctx(&dir.path().join("live"));
    gitquarry_core::crypto::bootstrap::get_or_create_cipher(live.backend().as_ref(), "test passphrase")
        .await
        .unwrap();
    let replica = dir.path().join("replica");
    std::fs::create_dir(&replica).unwrap();
    settings::put_settings(
        live.backend().as_ref(),
        &ServerSettings {
            backup_dest: Some(format!("path:{}", replica.display())),
            ..Default::default()
        },
        None,
        &live.cipher,
    )
    .await
    .unwrap();
    let purged = long_deleted(&live, "team/purged").await;
    let deleted = repo::create(&live, "team/deleted", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    repo::delete(&live, &deleted, "team/deleted").await.unwrap();
    let run = schedule::run_once(&live, Trigger::Cli).await.unwrap();
    assert_eq!(run.outcome, Outcome::Ok, "{:?}", run.failures);
    repo::purge(&live, &purged, "team/purged").await.unwrap();
    let run = schedule::run_once(&live, Trigger::Cli).await.unwrap();
    assert_eq!(run.outcome, Outcome::Ok, "{:?}", run.failures);

    let promoted = AppContext {
        backend: backend(&replica),
        ..ctx(&dir.path().join("promoted"))
    };
    assert_eq!(
        settings::list_deleted_repo_uids(promoted.backend().as_ref())
            .await
            .unwrap(),
        std::slice::from_ref(&deleted.uid)
    );
    let promoted = sweep(promoted).await;
    assert!(
        has_config(&promoted, &purged).await,
        "serving the replica wiped its only copy of a purged repo"
    );
    let kept = ResolvedRepo {
        remote: promoted.remote_for_uid(&purged.uid),
        uid: purged.uid,
    };
    repo::restore(&promoted, &kept).await.unwrap();
}
