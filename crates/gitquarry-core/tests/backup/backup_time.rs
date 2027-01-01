//! Time logged on issues and time estimates through a backup and back: 0.8.0 knows
//! nothing of them, so none lands in a bucket that release can still open.

use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_repo::Mode;
use gitquarry_core::backup::snapshot;
use gitquarry_core::migrations::{self, STREAM_READER_FLOOR, TIME_READER_FLOOR};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{backend, cipher};
use gitquarry_tracker::storage::issue_time::{self, TimeEntry, TimeKey};
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, put_issue};
use std::path::Path;
use std::sync::Arc;

/// A bucket that 0.8.0 can open.
async fn previous(root: &Path) -> Arc<dyn Backend> {
    let bucket = backend(root);
    let encryption = b"{\"salt\":\"test\"}".to_vec();
    let _ = bucket.put_cas(".conf/encryption.json", encryption, None).await.unwrap();
    migrations::raise_reader_floor(bucket.as_ref(), &cipher(), STREAM_READER_FLOOR)
        .await
        .unwrap();
    bucket
}

async fn floor(bucket: &dyn Backend) -> u32 {
    let stored = migrations::stored_version(bucket, &cipher()).await.unwrap();
    stored.min_reader
}

#[derive(Debug, Clone, Copy)]
enum Record {
    Entry,
    Estimate,
}

const BOTH: [Record; 2] = [Record::Entry, Record::Estimate];

fn key() -> TimeKey {
    TimeKey::new(1, &format!("{:032}-0123abcd", 7)).unwrap()
}

impl Record {
    fn at(self, repo: &Uid) -> String {
        match self {
            Record::Entry => format!("repos/{repo}/issue-time/{}.json", key().name()),
            Record::Estimate => format!("repos/{repo}/issues/1.json"),
        }
    }

    async fn store(self, bucket: &dyn Backend, repo: &Uid) {
        let stored = match self {
            Record::Entry => {
                let entry = TimeEntry {
                    minutes: 90,
                    ..TimeEntry::default()
                };
                issue_time::put(bucket, &cipher(), repo, &key(), &entry, None).await
            }
            Record::Estimate => {
                let issue = IssueMeta {
                    number: 1,
                    time_estimate: Some(90),
                    ..IssueMeta::default()
                };
                put_issue(bucket, &cipher(), repo, &issue, None).await
            }
        };
        assert_eq!(stored.unwrap(), Cas::Ok);
    }

    /// The minutes that `bucket` has of it.
    async fn held(self, bucket: &dyn Backend, repo: &Uid) -> Option<u32> {
        match self {
            Record::Entry => {
                let (entry, _) = issue_time::get(bucket, &cipher(), repo, &key()).await.unwrap();
                entry.map(|entry| entry.minutes)
            }
            Record::Estimate => {
                let (issue, _) = get_issue_unfiltered(bucket, &cipher(), repo, 1).await.unwrap();
                issue.and_then(|issue| issue.time_estimate)
            }
        }
    }

    /// `live`, where the first one is stored right before a copy that already took
    /// the floor reads its place.
    async fn stored_meanwhile(self, live: &Arc<dyn Backend>, repo: &Uid) -> Arc<Interrupted> {
        let at = self.at(repo);
        // Something for the copy to list there. What it holds is replaced below.
        let _ = live.put_cas(&at, b"placeholder".to_vec(), None).await.unwrap();
        let (bucket, uid, name) = (Arc::clone(live), repo.clone(), at.clone());
        let store = async move {
            migrations::raise_reader_floor(bucket.as_ref(), &cipher(), TIME_READER_FLOOR)
                .await
                .unwrap();
            assert_eq!(bucket.delete(&name).await.unwrap().confirmed, 1);
            self.store(bucket.as_ref(), &uid).await;
        };
        Arc::new(Interrupted::new(Arc::clone(live), Before::Get, at, store))
    }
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
async fn restored_time_raises_the_floor_the_snapshot_took_too_early() {
    for record in BOTH {
        let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
        let repo = Uid::new();
        let live = previous(dirs[0].path()).await;
        let raced = record.stored_meanwhile(&live, &repo).await;
        let backup = backend(dirs[1].path());
        let mut run = BackupRun::starting("test", Trigger::Cli);
        let src = Arc::clone(&raced) as Arc<dyn Backend>;
        let classes = [Class::Entities];
        snapshot::capture(&src, &cipher(), &backup, &cipher(), "s1", &classes, 1, &mut run)
            .await
            .unwrap();
        assert_eq!(run.failures_total, 0, "{run:?}");
        assert!(raced.happened().await);
        let fresh = backend(dirs[2].path());

        let report = snapshot::restore(&backup, &cipher(), fresh.as_ref(), &cipher(), "s1", Mode::Apply)
            .await
            .unwrap();

        assert!(report.failures.is_empty(), "{report:?}");
        assert_eq!(record.held(fresh.as_ref(), &repo).await, Some(90), "{record:?}");
        assert_eq!(floor(fresh.as_ref()).await, TIME_READER_FLOOR, "{record:?}");
    }
}

#[tokio::test]
async fn time_logged_during_a_backup_stays_out_of_a_replica_that_keeps_its_floor() {
    for record in BOTH {
        let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let repo = Uid::new();
        let live = previous(dirs[0].path()).await;
        // The way back to 0.8.0, which that release wrote.
        let kept = previous(dirs[1].path()).await;
        let raced = record.stored_meanwhile(&live, &repo).await;

        let run = replicate(&raced, &kept).await;

        assert!(raced.happened().await);
        assert_eq!(run.failures_total, 1, "{run:?}");
        assert_eq!(record.held(kept.as_ref(), &repo).await, None, "{record:?}");
        assert_eq!(floor(kept.as_ref()).await, STREAM_READER_FLOOR, "{record:?}");
    }
}

/// What s3db archives of a deleted entry goes along.
#[tokio::test]
async fn a_snapshot_with_a_deleted_entry_is_restored_whole() {
    let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let repo = Uid::new();
    let live = previous(dirs[0].path()).await;
    migrations::raise_reader_floor(live.as_ref(), &cipher(), TIME_READER_FLOOR)
        .await
        .unwrap();
    Record::Entry.store(live.as_ref(), &repo).await;
    issue_time::delete(live.as_ref(), &cipher(), &repo, &key())
        .await
        .unwrap();
    let backup = backend(dirs[1].path());
    let mut run = BackupRun::starting("test", Trigger::Cli);
    let classes = [Class::Entities];
    snapshot::capture(&live, &cipher(), &backup, &cipher(), "s1", &classes, 1, &mut run)
        .await
        .unwrap();
    assert_eq!(run.failures_total, 0, "{run:?}");
    let fresh = backend(dirs[2].path());
    let report = snapshot::restore(&backup, &cipher(), fresh.as_ref(), &cipher(), "s1", Mode::Apply)
        .await
        .unwrap();
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(Record::Entry.held(fresh.as_ref(), &repo).await, None);
    let prefix = format!("repos/{repo}/issue-time/");
    let count = async |bucket: &dyn Backend| bucket.list_prefix(&prefix).await.unwrap().len();
    let archived = count(live.as_ref()).await;
    assert!(archived > 0);
    assert_eq!(count(fresh.as_ref()).await, archived);
}
