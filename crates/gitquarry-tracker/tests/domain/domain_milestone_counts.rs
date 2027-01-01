use crate::common;

use common::{test_state, test_target};
use gitquarry_config::{CONFIDENTIAL_READER_FLOOR, DATA_VERSION};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::issue::{self, IssueEdit};
use gitquarry_tracker::domain::milestone::{self, IssuesRead};
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, put_issue};
use gitquarry_tracker::storage::milestones;
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::Viewer;
use s3db::Cas;
use serde_json::json;
use std::sync::Arc;

async fn issue_in(state: &TrackerState, target: &TrackerTarget, milestone: u64) -> u64 {
    let created = issue::create(state, target, "Bug", "b", "alice").await.unwrap();
    let _ = issue::edit(
        state,
        target,
        &Viewer::public(),
        created.number,
        IssueEdit {
            actor: "alice",
            title: "Bug",
            body: "b",
            labels_csv: "",
            assignees_csv: "",
            expected_version: None,
            milestone: Some(milestone),
            fields: Default::default(),
        },
        Locale::En,
    )
    .await
    .unwrap();
    created.number
}

async fn counts(state: &TrackerState, target: &TrackerTarget, number: u64) -> (u32, u32) {
    let stored = milestone::get(state, target, number).await.unwrap().unwrap();
    (stored.open_issues, stored.closed_issues)
}

/// Overwrites the stored counters behind the domain layer's back, the way a
/// lost update from an older tracker build would.
async fn corrupt_counts(state: &TrackerState, target: &TrackerTarget, number: u64, open: u32, closed: u32) {
    let (stored, etag) = milestones::get_milestone(state.backend.as_ref(), &state.cipher, &target.uid, number)
        .await
        .unwrap();
    let mut stored = stored.unwrap();
    stored.open_issues = open;
    stored.closed_issues = closed;
    let _ = milestones::put_milestone(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &stored,
        etag.as_deref(),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_bumps_are_not_lost_to_cas_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let created = milestone::create(&state, &target, "v1.0", "", "", "").await.unwrap();

    let bumps: Vec<_> = (0..6)
        .map(|_| {
            let (state, target) = (Arc::clone(&state), target.clone());
            tokio::spawn(async move { milestone::bump_counts(&state, &target, created.number, 1, 0).await })
        })
        .collect();
    for bump in bumps {
        bump.await.unwrap();
    }

    assert_eq!(counts(&state, &target, created.number).await, (6, 0));
}

#[tokio::test]
async fn bumping_a_missing_milestone_is_a_no_op() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    milestone::bump_counts(&state, &test_target(), 99, 1, 1).await;
}

#[tokio::test]
async fn recount_heals_counters_that_drifted() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let created = milestone::create(&state, &target, "v1.0", "", "", "").await.unwrap();
    issue_in(&state, &target, created.number).await;
    let second = issue_in(&state, &target, created.number).await;
    let _ = issue::close(&state, &target, &Viewer::public(), second, "tester", Locale::En)
        .await
        .unwrap();
    assert_eq!(counts(&state, &target, created.number).await, (1, 1));

    corrupt_counts(&state, &target, created.number, 7, 0).await;
    let healed = milestone::recount(&state, &target, created.number)
        .await
        .unwrap()
        .unwrap();

    assert_eq!((healed.open_issues, healed.closed_issues), (1, 1));
    assert_eq!(counts(&state, &target, created.number).await, (1, 1));
    assert!(milestone::recount(&state, &target, 99).await.unwrap().is_none());
}

#[tokio::test]
async fn reconcile_returns_the_derived_counts_and_stores_them_only_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let with_issue = milestone::create(&state, &target, "v1.0", "", "", "").await.unwrap();
    let empty = milestone::create(&state, &target, "v2.0", "", "", "").await.unwrap();
    issue_in(&state, &target, with_issue.number).await;
    corrupt_counts(&state, &target, with_issue.number, 0, 3).await;
    corrupt_counts(&state, &target, empty.number, 2, 2).await;

    let issues = issue::list_unfiltered(&state, &target, None).await.unwrap();
    let mut listed = milestone::list(&state, &target).await.unwrap().items;
    milestone::reconcile(
        &state,
        &target,
        &Viewer::public(),
        &mut listed,
        &issues,
        IssuesRead::Kept,
    )
    .await;
    assert!(listed.iter().all(|m| (m.open_issues, m.closed_issues) != (2, 2)));
    assert_eq!(counts(&state, &target, with_issue.number).await, (0, 3));
    assert_eq!(counts(&state, &target, empty.number).await, (2, 2));

    let mut listed = milestone::list(&state, &target).await.unwrap().items;
    milestone::reconcile(
        &state,
        &target,
        &Viewer::public(),
        &mut listed,
        &issues,
        IssuesRead::Fresh,
    )
    .await;

    let by_number = |n: u64| listed.iter().find(|m| m.number == n).unwrap();
    assert_eq!(
        (
            by_number(with_issue.number).open_issues,
            by_number(with_issue.number).closed_issues
        ),
        (1, 0)
    );
    assert_eq!(
        (
            by_number(empty.number).open_issues,
            by_number(empty.number).closed_issues
        ),
        (0, 0)
    );
    assert_eq!(counts(&state, &target, with_issue.number).await, (1, 0));
    assert_eq!(counts(&state, &target, empty.number).await, (0, 0));
}

/// Stores issue `number` as `confidential` or not, as marking and unmarking it
/// will, and moves the counters with it.
async fn mark(state: &TrackerState, target: &TrackerTarget, number: u64, confidential: bool) {
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let (issue, etag) = get_issue_unfiltered(backend, cipher, &target.uid, number)
        .await
        .unwrap();
    let before = issue.unwrap();
    let after = IssueMeta {
        confidential,
        ..before.clone()
    };
    let put = put_issue(backend, cipher, &target.uid, &after, etag.as_deref()).await;
    assert_eq!(put.unwrap(), Cas::Ok);
    let states = issue::workflow_states(state, target).await.unwrap();
    let (from, to) = (
        milestone::counted_in(&before, &states),
        milestone::counted_in(&after, &states),
    );
    milestone::move_counts(state, target, number, from, to).await;
}

#[tokio::test]
async fn marking_an_issue_takes_it_out_of_the_counters_and_unmarking_puts_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let floor = json!({ "version": CONFIDENTIAL_READER_FLOOR, "min_reader": CONFIDENTIAL_READER_FLOOR });
    let recorded = DATA_VERSION
        .put(state.backend.as_ref(), &state.cipher, &floor, None)
        .await;
    assert_eq!(recorded.unwrap(), Cas::Ok);
    let on = milestone::create(&state, &target, "v1.0", "", "", "")
        .await
        .unwrap()
        .number;
    let (open, closed) = (issue_in(&state, &target, on).await, issue_in(&state, &target, on).await);
    let sees = Viewer::account(Uid::new(), true);
    let close = issue::close(&state, &target, &sees, closed, "tester", Locale::En).await;
    assert_eq!(close.unwrap(), Cas::Ok);
    assert_eq!(counts(&state, &target, on).await, (1, 1));

    mark(&state, &target, open, true).await;
    assert_eq!(counts(&state, &target, on).await, (0, 1));
    mark(&state, &target, closed, true).await;
    assert_eq!(counts(&state, &target, on).await, (0, 0));
    // It comes back as what it is by then.
    let close = issue::close(&state, &target, &sees, open, "tester", Locale::En).await;
    assert_eq!(close.unwrap(), Cas::Ok);
    assert_eq!(counts(&state, &target, on).await, (0, 0));
    let healed = milestone::recount(&state, &target, on).await.unwrap().unwrap();
    assert_eq!((healed.open_issues, healed.closed_issues), (0, 0));

    mark(&state, &target, open, false).await;
    assert_eq!(counts(&state, &target, on).await, (0, 1));
    mark(&state, &target, closed, false).await;
    assert_eq!(counts(&state, &target, on).await, (0, 2));
    let recounted = milestone::recount(&state, &target, on).await.unwrap().unwrap();
    assert_eq!((recounted.open_issues, recounted.closed_issues), (0, 2));
}
