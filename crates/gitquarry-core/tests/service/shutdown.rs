//! `shutdown::Shutdown` as the sweeps and post-push tasks see it, and the
//! grace an operator can configure. The signal-driven drain of the whole
//! server is tested on the real binary in `gitquarry-server`.

use gitquarry_core::shutdown::{Grace, Unready};
use std::sync::Arc;
use std::time::Duration;

#[test]
fn the_grace_is_whole_seconds_from_one_to_an_hour() {
    assert_eq!(Grace::DEFAULT.duration(), Duration::from_secs(120));
    assert_eq!("1".parse::<Grace>().unwrap().duration(), Duration::from_secs(1));
    assert_eq!(" 3600 ".parse::<Grace>().unwrap().duration(), Duration::from_secs(3600));
    for bad in ["0", "3601", "2m", "-5", ""] {
        assert!(bad.parse::<Grace>().is_err(), "{bad:?}");
    }
}

#[test]
fn the_unready_phase_is_whole_seconds_up_to_five_minutes() {
    assert_eq!(Unready::DEFAULT.duration(), Duration::from_secs(5));
    assert_eq!("0".parse::<Unready>().unwrap().duration(), Duration::ZERO);
    assert_eq!("300".parse::<Unready>().unwrap().duration(), Duration::from_secs(300));
    for bad in ["301", "5s", "-1", ""] {
        assert!(bad.parse::<Unready>().is_err(), "{bad:?}");
    }
}

#[test]
fn withdrawing_fails_readiness_without_starting_the_drain() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    assert!(!ctx.shutdown.is_withdrawn());

    ctx.shutdown.withdraw();
    assert!(ctx.shutdown.is_withdrawn());
    assert!(!ctx.shutdown.is_draining());

    let other = tempfile::tempdir().unwrap();
    let fresh = gitquarry_test_support::ctx(other.path());
    fresh.shutdown.begin_drain();
    assert!(fresh.shutdown.is_withdrawn());
}

#[tokio::test]
async fn a_drain_waits_for_a_tracked_task_spawned_before_or_during_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let (before_tx, before_rx) = tokio::sync::oneshot::channel::<()>();
    ctx.shutdown.spawn(async move {
        let _ = before_rx.await;
    });
    assert!(!ctx.shutdown.is_draining());

    ctx.shutdown.begin_drain();
    let (during_tx, during_rx) = tokio::sync::oneshot::channel::<()>();
    ctx.shutdown.spawn(async move {
        let _ = during_rx.await;
    });

    assert!(ctx.shutdown.is_draining());
    assert_eq!(ctx.shutdown.in_flight().tasks, 2);
    let idle = ctx.shutdown.wait_idle();
    tokio::pin!(idle);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut idle)
            .await
            .is_err()
    );
    before_tx.send(()).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut idle)
            .await
            .is_err()
    );
    during_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), idle).await.unwrap();
}

#[tokio::test]
async fn the_periodic_sweeps_return_once_a_drain_starts() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let sweeps = tokio::spawn({
        let ctx = Arc::clone(&ctx);
        async move {
            tokio::join!(
                gitquarry_core::mirror::gc::run_periodic_sweep(Arc::clone(&ctx)),
                gitquarry_core::mirror::deleted_repo_sweep::run_periodic_sweep(Arc::clone(&ctx)),
                gitquarry_core::api::idempotency::run_periodic_sweep(Arc::clone(&ctx)),
                gitquarry_core::backup::schedule::run_periodic(
                    Arc::clone(&ctx),
                    gitquarry_test_support::no_kept_objects
                ),
            )
        }
    });
    // Past the first tick, which every interval fires at once.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!sweeps.is_finished());

    ctx.shutdown.begin_drain();

    tokio::time::timeout(Duration::from_secs(10), sweeps)
        .await
        .unwrap()
        .unwrap();
}

/// The fire-and-forget tasks a client action kicks off (a mirror's
/// last-access note, a release's source archives, a merged-MR notice, a
/// commit-signature warm-up) count as in flight, so a drain waits for them
/// within the grace instead of cutting them mid-write.
#[tokio::test]
async fn a_drain_waits_for_the_post_action_tasks_that_use_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();

    // Opening a mirror as a query is the public path that records its use in
    // the bucket, detached.
    let repo = ctx.create_repo("alice/repo").await.unwrap().unwrap();
    drop(ctx.open_mirror(&repo).await.unwrap());
    ctx.shutdown.spawn(async move {
        let _ = gate_rx.await;
    });
    ctx.shutdown.begin_drain();

    let idle = ctx.shutdown.wait_idle();
    tokio::pin!(idle);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut idle)
            .await
            .is_err()
    );
    gate_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), idle).await.unwrap();

    let recent =
        gitquarry_core::mirror::recent::recent_uids(ctx.backend.as_ref(), &ctx.cipher, Duration::from_secs(60))
            .await
            .unwrap();
    assert_eq!(recent, std::slice::from_ref(&repo.uid));
}

async fn waits_for_ever() {
    std::future::pending().await
}

#[tokio::test(start_paused = true)]
async fn a_drain_cuts_a_periodic_task_that_does_not_end_and_leaves_the_others_their_grace() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let (finish, finished) = tokio::sync::oneshot::channel::<()>();
    ctx.shutdown.spawn_periodic(waits_for_ever());
    ctx.shutdown.spawn(async move {
        let _ = finished.await;
    });
    assert_eq!(ctx.shutdown.in_flight().tasks, 2);

    // Without a drain it runs for as long as it wants.
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(ctx.shutdown.in_flight().tasks, 2);

    ctx.shutdown.begin_drain();
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(ctx.shutdown.in_flight().tasks, 1);
    finish.send(()).unwrap();
    ctx.shutdown.wait_idle().await;
}

#[tokio::test]
async fn the_running_tasks_are_named_after_their_functions_until_they_end() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    assert_eq!(ctx.shutdown.running_tasks(), "");
    ctx.shutdown.spawn(waits_for_ever());
    ctx.shutdown.spawn_periodic(waits_for_ever());
    let (finish, finished) = tokio::sync::oneshot::channel::<()>();
    ctx.shutdown.spawn(async move {
        let _ = finished.await;
    });

    let running = ctx.shutdown.running_tasks();
    assert!(running.contains("waits_for_ever x2"), "{running}");
    assert!(
        running.contains("the_running_tasks_are_named_after_their_functions_until_they_end"),
        "{running}"
    );

    finish.send(()).unwrap();
    while ctx.shutdown.in_flight().tasks > 2 {
        tokio::task::yield_now().await;
    }
    let running = ctx.shutdown.running_tasks();
    assert!(!running.contains("named_after"), "{running}");
}
