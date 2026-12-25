//! The scheduled backup with two servers on one bucket, as during a
//! blue-green deploy (#316): only one of them runs a backup that is due.

use gitquarry_core::app::AppContext;
use gitquarry_core::backup::report::{self, Outcome, Trigger};
use gitquarry_core::backup::{replica_mark, schedule};
use gitquarry_core::lease::{self, Lease};
use gitquarry_core::storage::entities::ServerSettings;
use gitquarry_core::storage::settings::{get_settings, put_settings};
use gitquarry_test_support::{ctx, no_kept_objects};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Two instances over one bucket, each with its own local directories, and a
/// backup to `self` enabled and never run.
async fn two_instances(root: &Path) -> (AppContext, AppContext) {
    let blue = ctx(&root.join("blue"));
    let green = AppContext {
        backend: Arc::clone(&blue.backend),
        ..ctx(&root.join("green"))
    };
    let (_, etag) = get_settings(blue.backend.as_ref(), &blue.cipher).await.unwrap();
    let settings = ServerSettings {
        backup_enabled: true,
        backup_dest: Some("self".to_string()),
        ..Default::default()
    };
    let _ = put_settings(blue.backend.as_ref(), &settings, etag.as_deref(), &blue.cipher)
        .await
        .unwrap();
    (blue, green)
}

async fn runs_recorded(ctx: &AppContext) -> usize {
    report::list_recent(ctx.backend.as_ref(), &ctx.cipher, report::LIST_LIMIT)
        .await
        .unwrap()
        .len()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_due_backup_is_run_by_only_one_of_two_instances() {
    let root = tempfile::tempdir().unwrap();
    let (blue, green) = two_instances(root.path()).await;

    let (by_blue, by_green) = tokio::join!(
        schedule::run_if_due(&blue, no_kept_objects),
        schedule::run_if_due(&green, no_kept_objects)
    );

    let ran: Vec<_> = [by_blue.unwrap(), by_green.unwrap()].into_iter().flatten().collect();
    assert_eq!(ran.len(), 1, "one due backup, run {} times", ran.len());
    assert_eq!(ran[0].outcome, Outcome::Ok, "run failed: {:?}", ran[0].error);
    assert!(matches!(ran[0].trigger, Trigger::Scheduled));
    assert_eq!(runs_recorded(&blue).await, 1);

    // And the one that didn't run it finds it done, not just held.
    assert!(schedule::run_if_due(&green, no_kept_objects).await.unwrap().is_none());
    assert!(schedule::run_if_due(&blue, no_kept_objects).await.unwrap().is_none());
    assert_eq!(runs_recorded(&blue).await, 1);
}

#[tokio::test]
async fn an_instance_leaves_a_due_backup_to_the_one_holding_its_lease() {
    let root = tempfile::tempdir().unwrap();
    let (blue, green) = two_instances(root.path()).await;
    let held = Lease::try_acquire(&blue.backend, &blue.cipher, schedule::LEASE, lease::TTL)
        .await
        .unwrap()
        .expect("a free lease was refused");

    assert!(schedule::run_if_due(&green, no_kept_objects).await.unwrap().is_none());
    assert_eq!(runs_recorded(&green).await, 0);

    held.release().await;
    assert!(schedule::run_if_due(&green, no_kept_objects).await.unwrap().is_some());
}

#[test]
fn a_due_backup_is_run_once_the_lease_of_a_killed_instance_expires() {
    let root = tempfile::tempdir().unwrap();
    let ttl = Duration::from_secs(2);
    let alive = tokio::runtime::Runtime::new().unwrap();
    let (blue, green) = alive.block_on(two_instances(root.path()));
    // Killed with the lease in hand: nothing renews it or gives it back.
    let killed = tokio::runtime::Runtime::new().unwrap();
    let held = killed.block_on(Lease::try_acquire(&blue.backend, &blue.cipher, schedule::LEASE, ttl));
    std::mem::forget(held.unwrap().expect("a free lease was refused"));
    killed.shutdown_background();

    alive.block_on(async {
        assert!(schedule::run_if_due(&green, no_kept_objects).await.unwrap().is_none());

        tokio::time::sleep(ttl + Duration::from_secs(1)).await;
        let run = schedule::run_if_due(&green, no_kept_objects).await.unwrap();
        assert_eq!(run.expect("the backup was never taken over").outcome, Outcome::Ok);
    });
}

#[tokio::test]
async fn an_instance_on_its_way_out_starts_no_scheduled_backup() {
    let root = tempfile::tempdir().unwrap();
    let (blue, green) = two_instances(root.path()).await;

    blue.shutdown.withdraw();
    assert!(schedule::run_if_due(&blue, no_kept_objects).await.unwrap().is_none());
    assert_eq!(runs_recorded(&blue).await, 0);

    assert!(schedule::run_if_due(&green, no_kept_objects).await.unwrap().is_some());
}

/// Its settings are the source's, so its destination is the source's too: the
/// replica itself, or the snapshots the source still writes.
#[tokio::test]
async fn a_backups_replica_starts_no_scheduled_backup() {
    let root = tempfile::tempdir().unwrap();
    let (served, _) = two_instances(root.path()).await;
    let mark = served.backend.put_cas(replica_mark::KEY, b"mark".to_vec(), None);
    let _ = mark.await.unwrap();

    assert!(schedule::run_if_due(&served, no_kept_objects).await.unwrap().is_none());
    assert_eq!(runs_recorded(&served).await, 0);

    let _ = served.backend.delete(replica_mark::KEY).await.unwrap();
    assert!(schedule::run_if_due(&served, no_kept_objects).await.unwrap().is_some());
}
