//! A backup from when an issue was public, restored now that it is confidential:
//! nothing of it may come back for anybody to read.

use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_issues::IssueOutcome::{self, *};
use gitquarry_core::backup::restore_issues::RestoredIssue;
use gitquarry_core::backup::restore_repo::{Mode, restore_repo};
use gitquarry_core::backup::snapshot;
use gitquarry_core::migrations::{
    self, CONFIDENTIAL_READER_FLOOR, QUESTION_READER_FLOOR, STREAM_READER_FLOOR, TIME_READER_FLOOR,
};
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, list_all_keys, put_json, settings};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{backend, cipher};
use gitquarry_tracker::storage::issue_questions::{self, IssueQuestion, QuestionKey};
use gitquarry_tracker::storage::issue_time::{self, TimeEntry, TimeKey};
use gitquarry_tracker::storage::issues::{
    IssueComment, IssueMeta, IssueStatus, add_issue_comment, get_issue_unfiltered, list_issue_comments, put_issue,
};
use gitquarry_tracker::storage::milestones::{MilestoneMeta, get_milestone, put_milestone};
use gitquarry_wire::tracker::{CLOSED_STATE_ID, OPEN_STATE_ID};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Each way back there is.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Path {
    Snapshot,
    RepoFromSnapshot,
    RepoFromReplica,
}

const PATHS: [Path; 3] = [Path::Snapshot, Path::RepoFromSnapshot, Path::RepoFromReplica];
const SNAPSHOT: &str = ".conf/backups/s1/";

struct Bucket {
    _dir: tempfile::TempDir,
    live: Arc<dyn Backend>,
    repo: Uid,
}

/// What a restore said of itself.
struct Told {
    failures: Vec<String>,
    issues: Vec<(u64, IssueOutcome)>,
}

impl Bucket {
    /// With a repo, in a bucket whose reader floor is `floor`.
    async fn new(floor: u32) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let live = backend(dir.path());
        let encryption = b"{\"salt\":\"test\"}".to_vec();
        let _ = live.put_cas(".conf/encryption.json", encryption, None).await.unwrap();
        migrations::raise_reader_floor(live.as_ref(), &cipher(), floor)
            .await
            .unwrap();
        let repo = Uid::new();
        let config = RepoConfig {
            full_name: "team/proj".to_string(),
            ..RepoConfig::default()
        };
        let stored = settings::put_repo_config(live.as_ref(), repo.as_str(), &config, None, &cipher()).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
        Bucket { _dir: dir, live, repo }
    }

    /// Stores it over whatever is there.
    async fn put(&self, issue: &IssueMeta) {
        store(&self.live, &self.repo, issue).await;
    }

    async fn issue(&self, number: u64) -> IssueMeta {
        let found = get_issue_unfiltered(self.live.as_ref(), &cipher(), &self.repo, number).await;
        found.unwrap().0.unwrap()
    }

    async fn comment(&self, number: u64, body: &str) {
        let comment = IssueComment {
            body: body.to_string(),
            ..IssueComment::default()
        };
        add_issue_comment(self.live.as_ref(), &cipher(), &self.repo, number, &comment)
            .await
            .unwrap();
    }

    async fn comments(&self, number: u64) -> Vec<String> {
        let listed = list_issue_comments(&self.live, &cipher(), &self.repo, number).await;
        listed.unwrap().into_iter().map(|(_id, comment)| comment.body).collect()
    }

    async fn drop_thread(&self, number: u64) {
        let prefixes = [
            format!("issues/{number}/"),
            format!("issue-questions/{number}-"),
            format!("issue-time/{number}-"),
        ];
        for prefix in prefixes {
            let prefix = format!("repos/{}/{prefix}", self.repo);
            for (key, _size) in self.live.list_prefix(&prefix).await.unwrap() {
                assert_eq!(self.live.delete(&key).await.unwrap().confirmed, 1);
            }
        }
    }

    /// Replaces the stored issue with something that isn't one, sealed or not.
    async fn damage(&self, number: u64, sealed: bool) {
        damage(&self.live, &self.issue_key(number), sealed).await;
    }

    fn issue_key(&self, number: u64) -> String {
        format!("repos/{}/issues/{number}.json", self.repo)
    }

    /// Brings the replica up to date. The snapshot beside it stays as it is.
    async fn replicate(&self, backup: &Arc<dyn Backend>) {
        let mut run = BackupRun::starting("test", Trigger::Cli);
        let (everything, keep) = (Selection::default(), ReplicaFloor::Keep);
        replica::sync(&self.live, &cipher(), backup, everything, 2, keep, &mut run)
            .await
            .unwrap();
        assert_eq!(run.failures_total, 0, "{run:?}");
    }

    async fn purge(&self) {
        let keys = list_all_keys(self.live.as_ref(), &format!("repos/{}/", self.repo)).await;
        let keys = keys.unwrap();
        assert_eq!(self.live.delete_many(&keys).await.unwrap().confirmed, keys.len());
    }

    /// A replica, and a snapshot `s1` beside it if `path` takes one.
    async fn back_up(&self, path: Path) -> (tempfile::TempDir, Arc<dyn Backend>) {
        let dir = tempfile::tempdir().unwrap();
        let backup = backend(dir.path());
        let mut run = BackupRun::starting("test", Trigger::Cli);
        let everything = Selection::default();
        let keep = ReplicaFloor::Keep;
        replica::sync(&self.live, &cipher(), &backup, everything, 2, keep, &mut run)
            .await
            .unwrap();
        if path != Path::RepoFromReplica {
            let classes = [Class::Entities];
            snapshot::capture(&self.live, &cipher(), &backup, &cipher(), "s1", &classes, 2, &mut run)
                .await
                .unwrap();
        }
        assert_eq!(run.failures_total, 0, "{run:?}");
        (dir, backup)
    }

    async fn restore(&self, backup: &Arc<dyn Backend>, path: Path, mode: Mode) -> Told {
        restore(&self.live, &self.repo, backup, path, mode).await
    }
}

async fn damage(bucket: &Arc<dyn Backend>, key: &str, sealed: bool) {
    let (_, etag) = bucket.get(key).await.unwrap();
    let etag = etag.as_deref();
    let written = if sealed {
        put_json(bucket.as_ref(), key, &["not", "an issue"], etag, &cipher()).await
    } else {
        bucket.put_cas(key, b"garbage".to_vec(), etag).await
    };
    assert_eq!(written.unwrap(), Cas::Ok);
}

async fn store(live: &Arc<dyn Backend>, repo: &Uid, issue: &IssueMeta) {
    let key = format!("repos/{repo}/issues/{}.json", issue.number);
    let (_, etag) = live.get(&key).await.unwrap();
    let stored = put_issue(live.as_ref(), &cipher(), repo, issue, etag.as_deref()).await;
    assert_eq!(stored.unwrap(), Cas::Ok);
}

async fn restore(live: &Arc<dyn Backend>, repo: &Uid, backup: &Arc<dyn Backend>, path: Path, mode: Mode) -> Told {
    let (failures, issues) = if path == Path::Snapshot {
        let report = snapshot::restore(backup, &cipher(), live.as_ref(), &cipher(), "s1", mode).await;
        let report = report.unwrap();
        (report.failures, report.issues)
    } else {
        let report = restore_repo(backup, live, &cipher(), repo, None, mode).await.unwrap();
        (report.failures, report.issues)
    };
    let issues = issues.into_iter().map(|issue| {
        let RestoredIssue {
            repo: of,
            number,
            outcome,
        } = issue;
        assert_eq!(of, *repo);
        (number, outcome)
    });
    Told {
        failures,
        issues: issues.collect(),
    }
}

/// Where the object that is live at `key` is in a backup that `path` takes.
fn held_at(path: Path, key: &str) -> String {
    let prefix = if path == Path::RepoFromReplica { "" } else { SNAPSHOT };
    format!("{prefix}{key}")
}

fn public(number: u64) -> IssueMeta {
    IssueMeta {
        number,
        title: format!("Issue {number}"),
        author: "alice".to_string(),
        created_at: format!("2027-01-01T00:00:{number:02}Z"),
        state: OPEN_STATE_ID.to_string(),
        ..IssueMeta::default()
    }
}

/// `issue` as it is once it is marked and assigned to `reader`.
fn marked(issue: &IssueMeta, reader: &Uid) -> IssueMeta {
    IssueMeta {
        title: "Token leak in the release job".to_string(),
        confidential: true,
        readers: vec![reader.clone()],
        assignees: vec!["carol".to_string()],
        assignee_uids: BTreeMap::from([("carol".to_string(), reader.clone())]),
        ..issue.clone()
    }
}

#[tokio::test]
async fn a_confidential_issue_stays_so_for_those_who_read_it_now() {
    for path in PATHS {
        let bucket = Bucket::new(CONFIDENTIAL_READER_FLOOR).await;
        let old = IssueMeta {
            assignees: vec!["bob".to_string()],
            assignee_uids: BTreeMap::from([("bob".to_string(), Uid::new())]),
            ..public(1)
        };
        bucket.put(&old).await;
        bucket.put(&public(2)).await;
        bucket.comment(1, "while it was public").await;
        let (_dir, backup) = bucket.back_up(path).await;
        let now = marked(&old, &Uid::new());
        bucket.put(&now).await;
        bucket.comment(1, "the token is 1234").await;

        let told = bucket.restore(&backup, path, Mode::DryRun).await;

        assert!(told.failures.is_empty(), "{path:?}: {:?}", told.failures);
        assert_eq!(told.issues, [(1, KeptConfidential)], "{path:?}");
        assert_eq!(bucket.issue(1).await, now, "{path:?}: a dry run writes nothing");

        let told = bucket.restore(&backup, path, Mode::Apply).await;

        assert!(told.failures.is_empty(), "{path:?}: {:?}", told.failures);
        assert_eq!(told.issues, [(1, KeptConfidential)], "{path:?}");
        let expected = IssueMeta {
            title: old.title.clone(),
            ..now
        };
        assert_eq!(bucket.issue(1).await, expected, "{path:?}");
        assert_eq!(bucket.issue(2).await, public(2), "{path:?}");
        assert_eq!(bucket.comments(1).await.len(), 2, "{path:?}");
    }
}

/// The backup would give back the access somebody has lost since.
#[tokio::test]
async fn whoever_stopped_being_a_reader_isnt_one_again() {
    for path in PATHS {
        let bucket = Bucket::new(CONFIDENTIAL_READER_FLOOR).await;
        let (former, current) = (Uid::new(), Uid::new());
        bucket.put(&marked(&public(1), &former)).await;
        let (_dir, backup) = bucket.back_up(path).await;
        bucket.put(&marked(&public(1), &current)).await;

        let told = bucket.restore(&backup, path, Mode::Apply).await;

        assert!(told.failures.is_empty(), "{path:?}: {:?}", told.failures);
        assert_eq!(told.issues, [], "{path:?}: the backup would have published nothing");
        let issue = bucket.issue(1).await;
        assert!(issue.confidential, "{path:?}");
        assert_eq!(issue.readers, [current], "{path:?}");
    }
}

/// A counter that 0.7.0 restored gave numbers out again. What was said of the live
/// issue stays there, under the other one.
#[tokio::test]
async fn another_issue_under_the_number_is_only_for_those_who_see_every_one() {
    for path in PATHS {
        for held in [public(1), marked(&public(1), &Uid::new())] {
            let bucket = Bucket::new(CONFIDENTIAL_READER_FLOOR).await;
            bucket.put(&held).await;
            let (_dir, backup) = bucket.back_up(path).await;
            let other = IssueMeta {
                author: "dave".to_string(),
                created_at: "2027-02-02T00:00:00Z".to_string(),
                ..public(1)
            };
            bucket.put(&marked(&other, &Uid::new())).await;

            let told = bucket.restore(&backup, path, Mode::Apply).await;

            assert!(told.failures.is_empty(), "{path:?}: {:?}", told.failures);
            assert_eq!(told.issues, [(1, OtherIssue)], "{path:?}");
            let issue = bucket.issue(1).await;
            assert_eq!((issue.author.as_str(), issue.confidential), ("alice", true), "{path:?}");
            assert_eq!(issue.readers, [], "{path:?}");
        }
    }
}

#[tokio::test]
async fn one_that_cant_be_read_now_comes_back_confidential() {
    for path in PATHS {
        for sealed in [true, false] {
            let bucket = Bucket::new(CONFIDENTIAL_READER_FLOOR).await;
            bucket.put(&public(1)).await;
            let (_dir, backup) = bucket.back_up(path).await;
            bucket.damage(1, sealed).await;

            let told = bucket.restore(&backup, path, Mode::Apply).await;

            assert!(told.failures.is_empty(), "{path:?}: {:?}", told.failures);
            assert_eq!(told.issues, [(1, LiveUnreadable)], "{path:?}, sealed: {sealed}");
            let issue = bucket.issue(1).await;
            assert_eq!(
                (issue.title.as_str(), issue.confidential),
                ("Issue 1", true),
                "{path:?}"
            );
            assert_eq!(issue.readers, [], "{path:?}");
        }
    }
}

/// No release has stored a confidential issue there, and making one would shut
/// 0.8.0 out for good.
#[tokio::test]
async fn a_damaged_issue_of_a_bucket_that_never_had_confidential_ones_comes_back_as_it_was() {
    for path in PATHS {
        let bucket = Bucket::new(STREAM_READER_FLOOR).await;
        bucket.put(&public(1)).await;
        let (_dir, backup) = bucket.back_up(path).await;
        bucket.damage(1, true).await;

        let told = bucket.restore(&backup, path, Mode::Apply).await;

        assert!(told.failures.is_empty(), "{path:?}: {:?}", told.failures);
        assert_eq!(told.issues, [], "{path:?}");
        assert_eq!(bucket.issue(1).await, public(1), "{path:?}");
        let stored = migrations::stored_version(bucket.live.as_ref(), &cipher()).await;
        assert_eq!(stored.unwrap().min_reader, STREAM_READER_FLOOR, "{path:?}");
    }
}

#[tokio::test]
async fn a_confidential_issue_stays_if_the_backup_has_a_damaged_one() {
    for path in PATHS {
        let bucket = Bucket::new(CONFIDENTIAL_READER_FLOOR).await;
        bucket.put(&public(1)).await;
        bucket.damage(1, true).await;
        let (_dir, backup) = bucket.back_up(path).await;
        let now = marked(&public(1), &Uid::new());
        bucket.put(&now).await;

        let told = bucket.restore(&backup, path, Mode::Apply).await;

        assert!(told.failures.is_empty(), "{path:?}: {:?}", told.failures);
        assert_eq!(told.issues, [(1, BackupUnreadable)], "{path:?}");
        assert_eq!(bucket.issue(1).await, now, "{path:?}");
    }
}

/// Its totals are answered to anybody, and the one of an issue that is
/// confidential now would tell of it.
#[tokio::test]
async fn a_restored_milestone_doesnt_count_an_issue_that_stays_confidential() {
    for path in PATHS {
        let bucket = Bucket::new(CONFIDENTIAL_READER_FLOOR).await;
        let open = |number| IssueMeta {
            milestone: Some(7),
            ..public(number)
        };
        let closed = |number| IssueMeta {
            state: CLOSED_STATE_ID.to_string(),
            status: IssueStatus::Closed,
            ..open(number)
        };
        for issue in [open(1), open(2), open(3), closed(4), closed(5), public(6)] {
            bucket.put(&issue).await;
        }
        for (number, open_issues, closed_issues) in [(7, 3, 2), (8, 4, 4)] {
            let milestone = MilestoneMeta {
                number,
                title: "1.0".to_string(),
                open_issues,
                closed_issues,
                ..MilestoneMeta::default()
            };
            let stored = put_milestone(bucket.live.as_ref(), &cipher(), &bucket.repo, &milestone, None).await;
            assert_eq!(stored.unwrap(), Cas::Ok);
        }
        let (_dir, backup) = bucket.back_up(path).await;
        for issue in [open(1), closed(4), closed(5), public(6)] {
            bucket.put(&marked(&issue, &Uid::new())).await;
        }

        let told = bucket.restore(&backup, path, Mode::Apply).await;

        assert!(told.failures.is_empty(), "{path:?}: {:?}", told.failures);
        for (number, totals) in [(7, (2, 0)), (8, (4, 4))] {
            let found = get_milestone(bucket.live.as_ref(), &cipher(), &bucket.repo, number).await;
            let milestone = found.unwrap().0.unwrap();
            assert_eq!(milestone.title, "1.0", "{path:?}");
            assert_eq!(
                (milestone.open_issues, milestone.closed_issues),
                totals,
                "{path:?}, {number}"
            );
        }
    }
}

/// A bucket where a confidential issue 1 had a secret in its thread, backed up by
/// then. It was taken out before the issue was made public.
async fn cleaned_and_published(path: Path) -> (Bucket, tempfile::TempDir, Arc<dyn Backend>) {
    let bucket = Bucket::new(
        QUESTION_READER_FLOOR
            .max(CONFIDENTIAL_READER_FLOOR)
            .max(TIME_READER_FLOOR),
    )
    .await;
    bucket.put(&marked(&public(1), &Uid::new())).await;
    bucket.comment(1, "the token is 1234").await;
    let question = IssueQuestion {
        body: "is 1234 the token?".to_string(),
        ..IssueQuestion::default()
    };
    issue_questions::add(bucket.live.as_ref(), &cipher(), &bucket.repo, 1, &question)
        .await
        .unwrap();
    let entry = TimeEntry {
        minutes: 90,
        note: "rotated 1234".to_string(),
        ..TimeEntry::default()
    };
    issue_time::add(bucket.live.as_ref(), &cipher(), &bucket.repo, 1, &entry)
        .await
        .unwrap();
    let (dir, backup) = bucket.back_up(path).await;
    bucket.drop_thread(1).await;
    bucket.put(&public(1)).await;
    (bucket, dir, backup)
}

async fn questions(bucket: &Bucket) -> Vec<QuestionKey> {
    issue_questions::list_keys(bucket.live.as_ref(), &bucket.repo)
        .await
        .unwrap()
}

async fn time(bucket: &Bucket) -> Vec<TimeKey> {
    issue_time::list_keys(bucket.live.as_ref(), &bucket.repo).await.unwrap()
}

#[tokio::test]
async fn nothing_said_on_an_issue_that_failed_to_restore_is_published() {
    for path in PATHS {
        let (bucket, _dir, backup) = cleaned_and_published(path).await;
        let key = held_at(path, &bucket.issue_key(1));
        let (_, etag) = backup.get(&key).await.unwrap();
        let broken = backup.put_cas(&key, b"garbage".to_vec(), etag.as_deref()).await;
        assert_eq!(broken.unwrap(), Cas::Ok);

        let told = bucket.restore(&backup, path, Mode::Apply).await;

        assert_eq!(told.failures.len(), 1, "{path:?}: {:?}", told.failures);
        assert!(told.failures[0].contains("weren't restored either"), "{path:?}");
        assert_eq!(bucket.issue(1).await, public(1), "{path:?}");
        assert!(bucket.comments(1).await.is_empty(), "{path:?}");
        assert!(questions(&bucket).await.is_empty(), "{path:?}");
        assert!(time(&bucket).await.is_empty(), "{path:?}");
    }
}

#[tokio::test]
async fn nothing_said_on_an_issue_that_the_backup_lacks_is_published() {
    for path in PATHS {
        let (bucket, _dir, backup) = cleaned_and_published(path).await;
        let key = held_at(path, &bucket.issue_key(1));
        assert_eq!(backup.delete(&key).await.unwrap().confirmed, 1);

        let told = bucket.restore(&backup, path, Mode::Apply).await;

        assert!(told.failures.is_empty(), "{path:?}: {:?}", told.failures);
        assert_eq!(told.issues, [(1, ThreadLeftOut)], "{path:?}");
        assert!(bucket.comments(1).await.is_empty(), "{path:?}");
        assert!(questions(&bucket).await.is_empty(), "{path:?}");
        assert!(time(&bucket).await.is_empty(), "{path:?}");
    }
}

/// Whoever reads the issue while the restore runs must not find the thread first.
#[tokio::test]
async fn an_issue_is_confidential_before_its_thread_comes_back() {
    for path in PATHS {
        let (bucket, _dir, backup) = cleaned_and_published(path).await;
        for collection in ["issues/1/", "issue-questions/", "issue-time/"] {
            bucket.drop_thread(1).await;
            bucket.put(&public(1)).await;
            let (live, repo) = (Arc::clone(&bucket.live), bucket.repo.clone());
            let look = async move {
                let found = get_issue_unfiltered(live.as_ref(), &cipher(), &repo, 1).await;
                assert!(found.unwrap().0.unwrap().confidential);
            };
            let under = format!("repos/{}/{collection}", bucket.repo);
            let watched = Interrupted::new(Arc::clone(&bucket.live), Before::PutUnder, under, look);
            let watched = Arc::new(watched);

            let live = Arc::clone(&watched) as Arc<dyn Backend>;
            let told = restore(&live, &bucket.repo, &backup, path, Mode::Apply).await;

            assert!(told.failures.is_empty(), "{path:?}: {:?}", told.failures);
            assert!(watched.happened().await, "{path:?}");
            assert_eq!(bucket.comments(1).await, ["the token is 1234"], "{path:?}");
            assert_eq!(questions(&bucket).await.len(), 1, "{path:?}");
            assert_eq!(time(&bucket).await.len(), 1, "{path:?}");
        }
    }
}

#[tokio::test]
async fn a_mark_made_while_the_restore_runs_is_kept() {
    for path in PATHS {
        let bucket = Bucket::new(CONFIDENTIAL_READER_FLOOR).await;
        bucket.put(&public(1)).await;
        let (_dir, backup) = bucket.back_up(path).await;
        let reader = Uid::new();
        let now = marked(&public(1), &reader);
        let (live, repo) = (Arc::clone(&bucket.live), bucket.repo.clone());
        let mark = async move { store(&live, &repo, &now).await };
        let key = bucket.issue_key(1);
        let raced = Arc::new(Interrupted::new(Arc::clone(&bucket.live), Before::Put, key, mark));

        let live = Arc::clone(&raced) as Arc<dyn Backend>;
        let told = restore(&live, &bucket.repo, &backup, path, Mode::Apply).await;

        assert!(raced.happened().await, "{path:?}");
        assert!(told.failures.is_empty(), "{path:?}: {:?}", told.failures);
        assert_eq!(told.issues, [(1, KeptConfidential)], "{path:?}");
        let issue = bucket.issue(1).await;
        assert!(issue.confidential, "{path:?}");
        assert_eq!(issue.readers, [reader], "{path:?}");
    }
}

#[tokio::test]
async fn a_bucket_without_the_repo_gets_its_issues_as_they_were() {
    let bucket = Bucket::new(CONFIDENTIAL_READER_FLOOR).await;
    let hidden = marked(&public(2), &Uid::new());
    bucket.put(&public(1)).await;
    bucket.put(&hidden).await;
    bucket.comment(1, "hello").await;
    let (_dir, backup) = bucket.back_up(Path::Snapshot).await;
    let dir = tempfile::tempdir().unwrap();
    let fresh = Bucket {
        live: backend(dir.path()),
        _dir: dir,
        repo: bucket.repo.clone(),
    };

    let told = fresh.restore(&backup, Path::Snapshot, Mode::Apply).await;

    assert!(told.failures.is_empty(), "{:?}", told.failures);
    assert_eq!(told.issues, []);
    assert_eq!(fresh.issue(1).await, public(1));
    assert_eq!(fresh.issue(2).await, hidden);
    assert_eq!(fresh.comments(1).await, ["hello"]);
}

/// The snapshot is older than the mark, and only the replica still has it.
#[tokio::test]
async fn an_issue_of_a_purged_repo_stays_confidential_if_the_replica_has_it_so() {
    for path in [Path::Snapshot, Path::RepoFromSnapshot] {
        let bucket = Bucket::new(CONFIDENTIAL_READER_FLOOR).await;
        for number in 1..=5 {
            bucket.put(&public(number)).await;
        }
        let (_dir, backup) = bucket.back_up(path).await;
        let reader = Uid::new();
        let other = IssueMeta {
            author: "dave".to_string(),
            ..public(2)
        };
        for issue in [public(1), other] {
            bucket.put(&marked(&issue, &reader)).await;
        }
        bucket.replicate(&backup).await;
        damage(&backup, &bucket.issue_key(3), true).await;
        damage(&backup, &bucket.issue_key(4), false).await;
        bucket.purge().await;
        let expected = [
            (1, KeptConfidential),
            (2, OtherIssue),
            (3, LiveUnreadable),
            (4, LiveUnreadable),
        ];

        for mode in [Mode::DryRun, Mode::Apply] {
            let told = bucket.restore(&backup, path, mode).await;

            assert!(told.failures.is_empty(), "{path:?}: {:?}", told.failures);
            assert_eq!(told.issues, expected, "{path:?}, {mode:?}");
        }

        let kept = IssueMeta {
            title: public(1).title,
            ..marked(&public(1), &reader)
        };
        assert_eq!(bucket.issue(1).await, kept, "{path:?}");
        for number in 2..=4 {
            let issue = bucket.issue(number).await;
            assert!(issue.confidential && issue.readers.is_empty(), "{path:?}: {issue:?}");
        }
        assert_eq!(bucket.issue(5).await, public(5), "{path:?}");
    }
}

/// The mark was taken off after the replica was made.
#[tokio::test]
async fn the_live_issue_counts_before_the_replicas() {
    for path in [Path::Snapshot, Path::RepoFromSnapshot] {
        let bucket = Bucket::new(CONFIDENTIAL_READER_FLOOR).await;
        bucket.put(&public(1)).await;
        let (_dir, backup) = bucket.back_up(path).await;
        bucket.put(&marked(&public(1), &Uid::new())).await;
        bucket.replicate(&backup).await;
        bucket.put(&public(1)).await;

        let told = bucket.restore(&backup, path, Mode::Apply).await;

        assert!(told.failures.is_empty(), "{path:?}: {:?}", told.failures);
        assert_eq!(told.issues, [], "{path:?}");
        assert_eq!(bucket.issue(1).await, public(1), "{path:?}");
    }
}
