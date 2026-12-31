use crate::common;

use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::issue::{self, IssueEdit};
use gitquarry_tracker::domain::milestone;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::milestones;
use gitquarry_wire::tracker::Viewer;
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
    milestone::reconcile(&state, &target, &mut listed, &issues, false).await;
    assert!(listed.iter().all(|m| (m.open_issues, m.closed_issues) != (2, 2)));
    assert_eq!(counts(&state, &target, with_issue.number).await, (0, 3));
    assert_eq!(counts(&state, &target, empty.number).await, (2, 2));

    let mut listed = milestone::list(&state, &target).await.unwrap().items;
    milestone::reconcile(&state, &target, &mut listed, &issues, true).await;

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
