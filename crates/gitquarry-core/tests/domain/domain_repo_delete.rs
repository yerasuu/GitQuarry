//! `domain::repo::delete`/`restore`/`purge` and the grace-window sweep
//! (`mirror::deleted_repo_sweep`) that ties them together.

use gitquarry_core::domain::repo;
use gitquarry_core::mirror::deleted_repo_sweep;
use gitquarry_core::storage;
use gitquarry_core::storage::entities::Visibility;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

#[tokio::test]
async fn delete_hides_the_repo_then_restore_undoes_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();

    repo::delete(&ctx, &resolved, "team/proj").await.unwrap();
    let (config, _etag) = resolved.remote.get_repo_config().await.unwrap();
    assert!(config.deleted_at.is_some());
    assert!(
        !storage::settings::list_visible_repo_uids(ctx.backend().as_ref())
            .await
            .unwrap()
            .contains(&resolved.uid)
    );
    assert!(
        storage::settings::list_deleted_repo_uids(ctx.backend().as_ref())
            .await
            .unwrap()
            .contains(&resolved.uid)
    );

    repo::restore(&ctx, &resolved).await.unwrap();
    let (config, _etag) = resolved.remote.get_repo_config().await.unwrap();
    assert!(config.deleted_at.is_none());
    assert!(
        storage::settings::list_visible_repo_uids(ctx.backend().as_ref())
            .await
            .unwrap()
            .contains(&resolved.uid)
    );
    assert!(
        !storage::settings::list_deleted_repo_uids(ctx.backend().as_ref())
            .await
            .unwrap()
            .contains(&resolved.uid)
    );
}

/// The sweep only purges what its index lists, so a repo deleted without an
/// entry there stayed in the bucket for good (#854). A directory sits where
/// the entry goes, so the bucket refuses it.
#[tokio::test]
async fn a_delete_the_sweep_would_never_see_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    let ctx = gitquarry_core::app::AppContext {
        backend: gitquarry_test_support::files_backend(&bucket),
        ..gitquarry_test_support::ctx(&dir.path().join("other"))
    };
    let resolved = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let entry = bucket.join(format!(".conf/index/repo-deleted/{}.json", resolved.uid));
    std::fs::create_dir_all(&entry).unwrap();

    assert!(repo::delete(&ctx, &resolved, "team/proj").await.is_err());

    let (config, _etag) = resolved.remote.get_repo_config().await.unwrap();
    assert_eq!(config.deleted_at, None);
    let visible = storage::settings::list_visible_repo_uids(ctx.backend().as_ref()).await;
    assert_eq!(visible.unwrap(), std::slice::from_ref(&resolved.uid));

    std::fs::remove_dir(&entry).unwrap();
    repo::delete(&ctx, &resolved, "team/proj").await.unwrap();
    let deleted = storage::settings::list_deleted_repo_uids(ctx.backend().as_ref()).await;
    assert_eq!(deleted.unwrap(), std::slice::from_ref(&resolved.uid));
}

#[tokio::test]
async fn delete_twice_and_restore_without_deleting_both_reject() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();

    assert!(repo::restore(&ctx, &resolved).await.is_err());
    repo::delete(&ctx, &resolved, "team/proj").await.unwrap();
    assert!(repo::delete(&ctx, &resolved, "team/proj").await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_deletes_let_exactly_one_win() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let resolved = Arc::new(
        repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
            .await
            .unwrap()
            .unwrap(),
    );

    // A delete that lost its CAS race used to report success anyway, so
    // several concurrent ones all came back `Ok`.
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let ctx = Arc::clone(&ctx);
            let resolved = Arc::clone(&resolved);
            tokio::spawn(async move { repo::delete(&ctx, &resolved, "team/proj").await.is_ok() })
        })
        .collect();
    let mut wins = 0;
    for task in tasks {
        if task.await.unwrap() {
            wins += 1;
        }
    }
    assert_eq!(wins, 1);
    let (config, _etag) = resolved.remote.get_repo_config().await.unwrap();
    assert!(config.deleted_at.is_some());
}

#[tokio::test]
async fn purge_wipes_the_repo_and_frees_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();

    repo::delete(&ctx, &resolved, "team/proj").await.unwrap();
    repo::purge(&ctx, &resolved, "team/proj").await.unwrap();

    assert!(!resolved.remote.exists().await.unwrap());
    assert!(ctx.resolve_repo("team/proj").await.unwrap().is_none());
    // The name claim was released -- a brand-new repo can take it again.
    assert!(
        repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn purge_on_a_live_repo_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();

    // Force-purge (the admin `purge_repo` action) only ever skips the rest
    // of an already-running grace window -- it must never be a shortcut
    // past `delete` itself.
    assert!(repo::purge(&ctx, &resolved, "team/proj").await.is_err());
    assert!(resolved.remote.exists().await.unwrap());
}

#[tokio::test]
async fn purge_over_a_stale_etag_conflicts_and_deletes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    repo::delete(&ctx, &resolved, "team/proj").await.unwrap();
    let (_config, planned) = resolved.remote.get_repo_config().await.unwrap();

    // Restored and deleted again after the plan was read: same state, new
    // deletion, and nobody reviewed purging this one.
    repo::restore(&ctx, &resolved).await.unwrap();
    repo::delete(&ctx, &resolved, "team/proj").await.unwrap();

    let outcome = repo::purge_over(&ctx, &resolved, "team/proj", &planned.unwrap())
        .await
        .unwrap();
    assert_eq!(outcome, storage::Cas::Conflict);
    assert!(resolved.remote.exists().await.unwrap());
    let (config, current) = resolved.remote.get_repo_config().await.unwrap();
    assert!(config.deleted_at.is_some());
    assert!(config.purge_started_at.is_none());

    let outcome = repo::purge_over(&ctx, &resolved, "team/proj", &current.unwrap())
        .await
        .unwrap();
    assert_eq!(outcome, storage::Cas::Ok);
    assert!(!resolved.remote.exists().await.unwrap());
}

#[tokio::test]
async fn restore_is_refused_while_a_purge_claims_the_repo() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    repo::delete(&ctx, &resolved, "team/proj").await.unwrap();
    // The state a purge leaves between its claim and the end of its wipe,
    // or after a wipe that failed half-way.
    let (current, etag) = resolved.remote.get_repo_config().await.unwrap();
    let claimed = gitquarry_core::storage::entities::RepoConfig {
        purge_started_at: Some(now_secs()),
        ..current
    };
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &claimed,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();

    assert!(repo::restore(&ctx, &resolved).await.is_err());
    let (current, etag) = resolved.remote.get_repo_config().await.unwrap();
    assert!(
        repo::restore_over(&ctx, &resolved, current, &etag.unwrap())
            .await
            .is_err()
    );
    let (config, _etag) = resolved.remote.get_repo_config().await.unwrap();
    assert!(config.deleted_at.is_some());

    // Running the purge again is what finishes a claimed repo.
    repo::purge(&ctx, &resolved, "team/proj").await.unwrap();
    assert!(!resolved.remote.exists().await.unwrap());
}

/// The index is what gets a deleted repo purged, so one off it stays for good.
#[tokio::test]
async fn a_repo_deleted_a_moment_ago_by_another_process_stays_in_the_sweeps_index() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = gitquarry_test_support::ctx(dir.path());
    let ctx = Arc::new(gitquarry_core::app::AppContext {
        backend: Arc::new(s3db::CachedBackend::new(
            elsewhere.backend(),
            s3db::CacheConfig::default(),
        )),
        cipher: Arc::clone(&elsewhere.cipher),
        ..gitquarry_test_support::ctx(&dir.path().join("server"))
    });
    let deleted = repo::create(&elsewhere, "team/deleted", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    // What the sweep drops from the index, which tells that it has ended.
    let live = repo::create(&elsewhere, "team/live", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    ctx.remote_for_uid(&deleted.uid).get_repo_config().await.unwrap();
    repo::delete(&elsewhere, &deleted, "team/deleted").await.unwrap();
    storage::settings::set_deleted_index(elsewhere.backend().as_ref(), &elsewhere.cipher, &live.uid, true).await;

    let sweep = tokio::spawn(deleted_repo_sweep::run_periodic_sweep(Arc::clone(&ctx)));
    let index = || async {
        storage::settings::list_deleted_repo_uids(elsewhere.backend().as_ref())
            .await
            .unwrap()
    };
    let ended = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while index().await.contains(&live.uid) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // The sweep may take the other one after this one.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    })
    .await;
    sweep.abort();
    ended.expect("the sweep never looked at the index");
    assert_eq!(index().await, std::slice::from_ref(&deleted.uid));
}

#[tokio::test]
async fn sweep_purges_only_repos_past_their_grace_window() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));

    let expired = repo::create(&ctx, "team/expired", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    repo::delete(&ctx, &expired, "team/expired").await.unwrap();
    // Backdate past the grace window directly through storage -- `delete`
    // itself always stamps "now", there's no public API for a fake past
    // deletion.
    let (current, etag) = expired.remote.get_repo_config().await.unwrap();
    let backdated = gitquarry_core::storage::entities::RepoConfig {
        deleted_at: Some(now_secs() - repo::DELETE_GRACE_SECS - 100),
        ..current
    };
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        expired.uid.as_str(),
        &backdated,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();

    let fresh = repo::create(&ctx, "team/fresh", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    repo::delete(&ctx, &fresh, "team/fresh").await.unwrap();

    // The periodic sweep's first tick fires immediately and the next is six
    // hours away, so polling until the expired repo is gone and then
    // aborting observes exactly one pass.
    let sweep = tokio::spawn(deleted_repo_sweep::run_periodic_sweep(Arc::clone(&ctx)));
    let purged = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while ctx.resolve_repo("team/expired").await.unwrap().is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    sweep.abort();
    purged.expect("the sweep never purged the expired repo");

    let still_there = ctx.resolve_repo("team/fresh").await.unwrap().unwrap();
    let (config, _etag) = still_there.remote.get_repo_config().await.unwrap();
    assert!(config.deleted_at.is_some());
}

#[test]
fn grace_seconds_remaining_hits_zero_once_expired() {
    assert!(repo::grace_seconds_remaining(now_secs()) > repo::DELETE_GRACE_SECS - 5);
    assert_eq!(
        repo::grace_seconds_remaining(now_secs() - repo::DELETE_GRACE_SECS - 100),
        0
    );
}

/// The Files driver, because its delete reports a key whose lock it can't
/// take as unconfirmed instead of failing, which is how a backend's
/// best-effort batch delete looks when part of it doesn't land.
#[cfg(unix)]
#[tokio::test]
async fn a_wipe_that_leaves_objects_fails_and_can_run_again() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    let ctx = gitquarry_core::app::AppContext {
        backend: gitquarry_test_support::files_backend(&bucket),
        ..gitquarry_test_support::ctx(dir.path())
    };
    let resolved = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let stuck = format!("repos/{}/objects/pack/stuck.pack", resolved.uid.as_str());
    let _ = ctx.backend().put_cas(&stuck, b"pack".to_vec(), None).await.unwrap();
    let lock = bucket.join(format!("{stuck}.s3dblock"));
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o400)).unwrap();
    repo::delete(&ctx, &resolved, "team/proj").await.unwrap();

    let failed = repo::purge(&ctx, &resolved, "team/proj").await;
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(failed.is_err());
    // The manifest and config outlive the rest, so the half-wiped repo is
    // still listed, deleted and claimed, and can't be restored broken.
    let (config, _etag) = resolved.remote.get_repo_config().await.unwrap();
    assert!(config.deleted_at.is_some());
    assert!(config.purge_started_at.is_some());
    assert!(repo::restore(&ctx, &resolved).await.is_err());
    assert!(
        storage::remote::list_repo_paths(ctx.backend().as_ref())
            .await
            .unwrap()
            .contains(&resolved.uid)
    );

    repo::purge(&ctx, &resolved, "team/proj").await.unwrap();
    let prefix = format!("repos/{}/", resolved.uid.as_str());
    assert!(ctx.backend().list_prefix(&prefix).await.unwrap().is_empty());
}

/// A manifest that outlives its config reads as a live repo with default
/// settings, which the deleted-repo sweep drops and never purges.
#[cfg(unix)]
#[tokio::test]
async fn a_wipe_that_leaves_the_manifest_keeps_the_config_too() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    let ctx = gitquarry_core::app::AppContext {
        backend: gitquarry_test_support::files_backend(&bucket),
        ..gitquarry_test_support::ctx(dir.path())
    };
    let resolved = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    repo::delete(&ctx, &resolved, "team/proj").await.unwrap();
    let manifest = format!(
        "repos/{}/{}.s3dblock",
        resolved.uid.as_str(),
        storage::remote::MANIFEST_SUFFIX
    );
    let lock = bucket.join(manifest);
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o400)).unwrap();

    let failed = repo::purge(&ctx, &resolved, "team/proj").await;
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(failed.is_err());
    assert!(resolved.remote.exists().await.unwrap());
    let (config, etag) = resolved.remote.get_repo_config().await.unwrap();
    assert!(etag.is_some());
    assert!(config.deleted_at.is_some());
    assert!(config.purge_started_at.is_some());

    repo::purge(&ctx, &resolved, "team/proj").await.unwrap();
    let prefix = format!("repos/{}/", resolved.uid.as_str());
    assert!(ctx.backend().list_prefix(&prefix).await.unwrap().is_empty());
}

/// A move between a purge's claim and the end of its wipe would leave the
/// new name claimed by an emptied repo.
#[tokio::test]
async fn a_deleted_or_purging_repo_cannot_be_moved() {
    use gitquarry_core::storage::entities::OwnerRef;

    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let owner = gitquarry_test_support::account(&ctx, "dest", None).await;
    let resolved = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    repo::delete(&ctx, &resolved, "team/proj").await.unwrap();

    let moved = repo::rename(
        &ctx,
        &resolved,
        "team/proj",
        "dest/proj",
        OwnerRef::User(owner.uid.clone()),
        None,
        gitquarry_i18n::Locale::En,
    )
    .await;
    assert!(moved.is_err());
    assert!(ctx.resolve_repo("dest/proj").await.unwrap().is_none());

    let (current, etag) = resolved.remote.get_repo_config().await.unwrap();
    let claimed = gitquarry_core::storage::entities::RepoConfig {
        purge_started_at: Some(now_secs()),
        ..current
    };
    let _ = storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &claimed,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    let (_, etag) = resolved.remote.get_repo_config().await.unwrap();
    let moved = repo::rename_over(
        &ctx,
        &resolved,
        "team/proj",
        "dest/proj",
        OwnerRef::User(owner.uid),
        None,
        &etag.unwrap(),
    )
    .await;
    assert!(moved.is_err());
    assert!(ctx.resolve_repo("dest/proj").await.unwrap().is_none());
    let (config, _etag) = resolved.remote.get_repo_config().await.unwrap();
    assert_eq!(config.full_name, "team/proj");
}
