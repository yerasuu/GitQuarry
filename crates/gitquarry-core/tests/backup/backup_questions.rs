//! Questions on issues through a backup and back: 0.8.0 knows nothing of them,
//! so none lands in a bucket that release can still open.

use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_repo::Mode;
use gitquarry_core::backup::snapshot;
use gitquarry_core::migrations::{self, QUESTION_READER_FLOOR, STREAM_READER_FLOOR};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{backend, cipher};
use gitquarry_tracker::storage::issue_questions::{self, IssueQuestion, Person, QuestionKey, QuestionState};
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

fn question() -> IssueQuestion {
    let [asked_by, to] = ["alice", "bob"].map(|name| Person {
        username: name.to_string(),
        uid: Uid::new(),
    });
    IssueQuestion {
        asked_by,
        to,
        body: "Which one?".to_string(),
        created_at: "2027-01-01T00:00:00Z".to_string(),
        state: QuestionState::Open,
        unsettled: false,
    }
}

fn key() -> QuestionKey {
    QuestionKey::new(1, &format!("{:032}-0123abcd", 7)).unwrap()
}

async fn held(bucket: &dyn Backend, repo: &Uid) -> Option<IssueQuestion> {
    issue_questions::get(bucket, &cipher(), repo, &key()).await.unwrap().0
}

/// `live`, whose first question is stored right before a copy that already took
/// the floor reads its place.
async fn asked_meanwhile(live: &Arc<dyn Backend>, repo: &Uid, question: &IssueQuestion) -> Arc<Interrupted> {
    let at = format!("repos/{repo}/issue-questions/1-{}.json", key().id());
    // Something for the copy to list there. What it holds is replaced below.
    let _ = live.put_cas(&at, b"placeholder".to_vec(), None).await.unwrap();
    let (bucket, uid, question) = (Arc::clone(live), repo.clone(), question.clone());
    let name = at.clone();
    let ask = async move {
        migrations::raise_reader_floor(bucket.as_ref(), &cipher(), QUESTION_READER_FLOOR)
            .await
            .unwrap();
        assert_eq!(bucket.delete(&name).await.unwrap().confirmed, 1);
        let stored = issue_questions::put(bucket.as_ref(), &cipher(), &uid, &key(), &question, None).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
    };
    Arc::new(Interrupted::new(Arc::clone(live), Before::Get, at, ask))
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
async fn a_restored_question_raises_the_floor_the_snapshot_took_too_early() {
    let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let (repo, question) = (Uid::new(), question());
    let live = previous(dirs[0].path()).await;
    let raced = asked_meanwhile(&live, &repo, &question).await;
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
    assert_eq!(held(fresh.as_ref(), &repo).await, Some(question));
    assert_eq!(floor(fresh.as_ref()).await, QUESTION_READER_FLOOR);
}

#[tokio::test]
async fn a_question_asked_during_a_backup_stays_out_of_a_replica_that_keeps_its_floor() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let repo = Uid::new();
    let live = previous(dirs[0].path()).await;
    // The way back to 0.8.0, which that release wrote.
    let kept = previous(dirs[1].path()).await;
    let raced = asked_meanwhile(&live, &repo, &question()).await;

    let run = replicate(&raced, &kept).await;

    assert!(raced.happened().await);
    assert_eq!(run.failures_total, 1, "{run:?}");
    assert!(run.failures[0].contains("/issue-questions/"), "{run:?}");
    assert_eq!(held(kept.as_ref(), &repo).await, None);
    assert_eq!(floor(kept.as_ref()).await, STREAM_READER_FLOOR);
}

#[tokio::test]
async fn a_question_asked_during_a_backup_raises_the_floor_of_a_replica_of_this_release() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let (repo, question) = (Uid::new(), question());
    let live = previous(dirs[0].path()).await;
    let replica = backend(dirs[1].path());
    let raced = asked_meanwhile(&live, &repo, &question).await;

    let run = replicate(&raced, &replica).await;

    assert!(raced.happened().await);
    assert_eq!(run.failures_total, 0, "{run:?}");
    assert_eq!(held(replica.as_ref(), &repo).await, Some(question));
    assert_eq!(floor(replica.as_ref()).await, QUESTION_READER_FLOOR);
}
