//! What an issue page tells of the other issues comes from an index that no backup
//! carries: after a restore it must not answer with what the issues said before.

use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_repo::{Mode, restore_repo};
use gitquarry_core::backup::snapshot;
use gitquarry_core::storage::Cas;
use gitquarry_test_support::{TrackerFixture, backend, cipher, tracker_fixture};
use gitquarry_tracker::domain::issue::{self, IssueRef};
use gitquarry_tracker::storage::issue_index;
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, put_issue};
use gitquarry_wire::tracker::Viewer;
use std::time::Duration;

async fn store(f: &TrackerFixture, issue: &IssueMeta) {
    let live = f.ctx.backend();
    let found = get_issue_unfiltered(live.as_ref(), &f.ctx.cipher, &f.repo.uid, issue.number).await;
    let (_, etag) = found.unwrap();
    let stored = put_issue(live.as_ref(), &f.ctx.cipher, &f.repo.uid, issue, etag.as_deref()).await;
    assert_eq!(stored.unwrap(), Cas::Ok);
}

/// The children of issue 1 and the issues that mention it, as its page has them.
async fn page(f: &TrackerFixture) -> [Vec<u64>; 2] {
    let found = issue::relations(&f.tracker, &f.target, &Viewer::public(), 1).await;
    let relations = found.unwrap().unwrap();
    [relations.children.issues, relations.mentioned_in.issues]
        .map(|issues| issues.iter().map(|issue: &IssueRef| issue.number).collect())
}

/// The first view of a repo without an index has it built in the background.
async fn wait_for_the_index(f: &TrackerFixture) {
    for _ in 0..400 {
        let state = issue_index::read_state(f.ctx.backend().as_ref(), &f.repo.uid).await;
        if state.unwrap().trusted() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the issue index was never built");
}

#[tokio::test]
async fn an_issue_page_follows_the_issues_that_a_restore_brings_back() {
    for whole in [true, false] {
        let f = tracker_fixture(&[("README.md", "hello\n")]).await;
        let live = f.ctx.backend();
        let encryption = b"{\"salt\":\"test\"}".to_vec();
        let _ = live.put_cas(".conf/encryption.json", encryption, None).await.unwrap();
        let bare = |number| IssueMeta {
            number,
            title: format!("Issue {number}"),
            ..IssueMeta::default()
        };
        let child = IssueMeta {
            parent: Some(1),
            ..bare(2)
        };
        let mention = IssueMeta {
            body: "see #1".to_string(),
            ..bare(3)
        };
        for issue in [&bare(1), &child, &mention] {
            store(&f, issue).await;
        }
        let dir = tempfile::tempdir().unwrap();
        let backup = backend(dir.path());
        let mut run = BackupRun::starting("test", Trigger::Cli);
        let (everything, keep) = (Selection::default(), ReplicaFloor::Keep);
        replica::sync(&live, &cipher(), &backup, everything, 2, keep, &mut run)
            .await
            .unwrap();
        let classes = [Class::Entities];
        snapshot::capture(&live, &cipher(), &backup, &cipher(), "s1", &classes, 2, &mut run)
            .await
            .unwrap();
        assert_eq!(run.failures_total, 0, "{run:?}");
        for number in [2, 3] {
            store(&f, &bare(number)).await;
        }
        assert_eq!(page(&f).await, [const { Vec::<u64>::new() }; 2]);
        wait_for_the_index(&f).await;

        for mode in [Mode::DryRun, Mode::Apply] {
            let failures = if whole {
                let report = snapshot::restore(&backup, &cipher(), live.as_ref(), &cipher(), "s1", mode).await;
                report.unwrap().failures
            } else {
                let report = restore_repo(&backup, &live, &cipher(), &f.repo.uid, None, mode).await;
                report.unwrap().failures
            };
            assert!(failures.is_empty(), "{failures:?}");

            let state = issue_index::read_state(live.as_ref(), &f.repo.uid).await.unwrap();
            assert_eq!(state.trusted(), mode == Mode::DryRun, "whole: {whole}");
        }

        assert_eq!(page(&f).await, [vec![2], vec![3]], "whole: {whole}");
    }
}
