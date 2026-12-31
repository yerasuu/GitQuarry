//! Confidential issues through a backup and back: 0.8.0 would show them to
//! anyone, so none lands in a bucket that release can still open.

use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_repo::Mode;
use gitquarry_core::backup::snapshot;
use gitquarry_core::migrations::{self, CONFIDENTIAL_READER_FLOOR, STREAM_READER_FLOOR};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{backend, cipher};
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, list_issues_unfiltered, put_issue};
use std::path::Path;
use std::sync::Arc;

const ENCRYPTION: &str = ".conf/encryption.json";
const ISSUES: u64 = 9;

/// A bucket that 0.8.0 can open.
async fn previous(root: &Path) -> Arc<dyn Backend> {
    let bucket = backend(root);
    let _ = bucket
        .put_cas(ENCRYPTION, b"{\"salt\":\"test\"}".to_vec(), None)
        .await
        .unwrap();
    migrations::raise_reader_floor(bucket.as_ref(), &cipher(), STREAM_READER_FLOOR)
        .await
        .unwrap();
    bucket
}

async fn floor(bucket: &dyn Backend) -> u32 {
    let stored = migrations::stored_version(bucket, &cipher()).await.unwrap();
    stored.min_reader
}

/// The issues `bucket` has of `repo`, and which of them are confidential.
async fn held(bucket: &Arc<dyn Backend>, repo: &Uid) -> (usize, Vec<u64>) {
    let issues = list_issues_unfiltered(bucket, &cipher(), repo).await.unwrap();
    let confidential = issues.iter().filter(|issue| issue.confidential);
    (issues.len(), confidential.map(|issue| issue.number).collect())
}

/// `live` with [`ISSUES`] public issues, where the last one is marked
/// confidential right before a copy that already took the floor reads it. The
/// others keep the two in different batches.
async fn marked_meanwhile(live: &Arc<dyn Backend>, repo: &Uid) -> Arc<Interrupted> {
    for number in 1..=ISSUES {
        let issue = IssueMeta {
            number,
            title: "Token leak".to_string(),
            ..IssueMeta::default()
        };
        let stored = put_issue(live.as_ref(), &cipher(), repo, &issue, None).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
    }
    let (bucket, uid) = (Arc::clone(live), repo.clone());
    let mark = async move {
        migrations::raise_reader_floor(bucket.as_ref(), &cipher(), CONFIDENTIAL_READER_FLOOR)
            .await
            .unwrap();
        let (issue, etag) = get_issue_unfiltered(bucket.as_ref(), &cipher(), &uid, ISSUES)
            .await
            .unwrap();
        let marked = IssueMeta {
            confidential: true,
            readers: vec![Uid::new()],
            ..issue.unwrap()
        };
        let stored = put_issue(bucket.as_ref(), &cipher(), &uid, &marked, etag.as_deref()).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
    };
    let key = format!("repos/{repo}/issues/{ISSUES}.json");
    Arc::new(Interrupted::new(Arc::clone(live), Before::Get, key, mark))
}

async fn replicate(live: &Arc<Interrupted>, dest: &Arc<dyn Backend>) -> BackupRun {
    let live = Arc::clone(live) as Arc<dyn Backend>;
    let mut run = BackupRun::starting("test", Trigger::Cli);
    let everything = Selection::default();
    replica::sync(&live, &cipher(), dest, everything, 1, ReplicaFloor::Keep, &mut run)
        .await
        .unwrap();
    run
}

#[tokio::test]
async fn a_restored_confidential_issue_raises_the_floor_the_snapshot_took_too_early() {
    let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let repo = Uid::new();
    let live = previous(dirs[0].path()).await;
    let raced = marked_meanwhile(&live, &repo).await;
    let backup = backend(dirs[1].path());
    let mut run = BackupRun::starting("test", Trigger::Cli);
    let src = Arc::clone(&raced) as Arc<dyn Backend>;
    snapshot::capture(
        &src,
        &cipher(),
        &backup,
        &cipher(),
        "s1",
        &[Class::Entities],
        2,
        &mut run,
    )
    .await
    .unwrap();
    assert_eq!(run.failures_total, 0, "{run:?}");
    assert!(raced.happened().await);
    let fresh = backend(dirs[2].path());

    let report = snapshot::restore(&backup, &cipher(), fresh.as_ref(), &cipher(), "s1", Mode::Apply)
        .await
        .unwrap();

    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(held(&fresh, &repo).await, (ISSUES as usize, vec![ISSUES]));
    assert_eq!(floor(fresh.as_ref()).await, CONFIDENTIAL_READER_FLOOR);
}

#[tokio::test]
async fn an_issue_marked_during_a_backup_stays_out_of_a_replica_that_keeps_its_floor() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let repo = Uid::new();
    let live = previous(dirs[0].path()).await;
    // The way back to 0.8.0, which that release wrote.
    let kept = previous(dirs[1].path()).await;
    let raced = marked_meanwhile(&live, &repo).await;

    let run = replicate(&raced, &kept).await;

    assert!(raced.happened().await);
    assert_eq!(run.failures_total, 1, "{run:?}");
    assert!(run.failures[0].contains("/issues/"), "{run:?}");
    assert_eq!(held(&kept, &repo).await, (ISSUES as usize - 1, vec![]));
    assert_eq!(floor(kept.as_ref()).await, STREAM_READER_FLOOR);
}

#[tokio::test]
async fn an_issue_marked_during_a_backup_raises_the_floor_of_a_replica_of_this_release() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let repo = Uid::new();
    let live = previous(dirs[0].path()).await;
    let replica = backend(dirs[1].path());
    let raced = marked_meanwhile(&live, &repo).await;

    let run = replicate(&raced, &replica).await;

    assert!(raced.happened().await);
    assert_eq!(run.failures_total, 0, "{run:?}");
    assert_eq!(held(&replica, &repo).await, (ISSUES as usize, vec![ISSUES]));
    assert_eq!(floor(replica.as_ref()).await, CONFIDENTIAL_READER_FLOOR);
}
