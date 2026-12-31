use crate::common;

use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::issue::*;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issues::{self, IssueMeta, IssueStatus};
use gitquarry_wire::tracker::Viewer;
use s3db::Cas;

async fn issues(state: &TrackerState, target: &TrackerTarget, count: usize) -> Vec<u64> {
    let mut numbers = Vec::with_capacity(count);
    for i in 0..count {
        numbers.push(
            create(state, target, &format!("Issue {i}"), "", "alice")
                .await
                .unwrap()
                .number,
        );
    }
    numbers
}

async fn set(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    parent: Option<u64>,
    blocks: &[u64],
    blocked_by: &[u64],
    estimate: Option<u32>,
) -> anyhow::Result<Cas> {
    let edit = RelationsEdit {
        actor: "alice",
        parent,
        blocks,
        blocked_by,
        estimate,
        is_moderator: true,
    };
    edit_relations(state, target, &Viewer::public(), number, edit, Locale::En).await
}

async fn stored(state: &TrackerState, target: &TrackerTarget, number: u64) -> IssueMeta {
    get_unfiltered(state, target, number).await.unwrap().unwrap()
}

fn invalid(result: anyhow::Result<Cas>) -> String {
    match result.expect_err("expected a refusal").downcast::<DomainError>() {
        Ok(DomainError::Invalid(message)) => message,
        other => panic!("expected DomainError::Invalid, got {other:?}"),
    }
}

#[tokio::test]
async fn parent_and_estimate_are_stored_and_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let n = issues(&state, &target, 2).await;

    let cas = set(&state, &target, n[1], Some(n[0]), &[], &[], Some(5)).await.unwrap();
    assert_eq!(cas, Cas::Ok);
    let issue = stored(&state, &target, n[1]).await;
    assert_eq!(issue.parent, Some(n[0]));
    assert_eq!(issue.estimate, Some(5));

    let _ = set(&state, &target, n[1], None, &[], &[], None).await.unwrap();
    let issue = stored(&state, &target, n[1]).await;
    assert_eq!(issue.parent, None);
    assert_eq!(issue.estimate, None);
}

#[tokio::test]
async fn a_number_that_is_no_issue_of_this_repo_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let other_repo = test_target();
    let n = issues(&state, &target, 1).await;
    let elsewhere = issues(&state, &other_repo, 3).await;

    let message = invalid(set(&state, &target, n[0], Some(elsewhere[2]), &[], &[], None).await);
    assert!(message.contains(&format!("#{}", elsewhere[2])), "{message}");
    invalid(set(&state, &target, n[0], None, &[99], &[], None).await);
    invalid(set(&state, &target, n[0], None, &[], &[99], None).await);
    assert!(stored(&state, &target, n[0]).await.parent.is_none());
}

#[tokio::test]
async fn editing_an_issue_that_does_not_exist_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    issues(&state, &target, 1).await;
    let err = set(&state, &target, 7, None, &[], &[], None).await.unwrap_err();
    assert!(matches!(
        err.downcast_ref::<DomainError>(),
        Some(DomainError::NotFound(_))
    ));
}

#[tokio::test]
async fn an_issue_cannot_name_itself() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let n = issues(&state, &target, 1).await;
    invalid(set(&state, &target, n[0], Some(n[0]), &[], &[], None).await);
    invalid(set(&state, &target, n[0], None, &[n[0]], &[], None).await);
    invalid(set(&state, &target, n[0], None, &[], &[n[0]], None).await);
}

#[tokio::test]
async fn a_parent_below_the_issue_is_refused_as_a_loop() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let n = issues(&state, &target, 3).await;
    // n[2] -> n[1] -> n[0]
    let _ = set(&state, &target, n[1], Some(n[0]), &[], &[], None).await.unwrap();
    let _ = set(&state, &target, n[2], Some(n[1]), &[], &[], None).await.unwrap();

    let message = invalid(set(&state, &target, n[0], Some(n[2]), &[], &[], None).await);
    assert!(message.contains("loop"), "{message}");
    assert!(stored(&state, &target, n[0]).await.parent.is_none());
}

#[tokio::test]
async fn a_parent_chain_deeper_than_the_bound_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let n = issues(&state, &target, 34).await;
    for pair in n.windows(2).take(32) {
        let _ = set(&state, &target, pair[1], Some(pair[0]), &[], &[], None)
            .await
            .unwrap();
    }
    let message = invalid(set(&state, &target, n[33], Some(n[32]), &[], &[], None).await);
    assert!(message.contains("32"), "{message}");
}

#[tokio::test]
async fn a_number_listed_twice_is_refused_within_and_across_lists() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let n = issues(&state, &target, 2).await;
    invalid(set(&state, &target, n[0], None, &[n[1], n[1]], &[], None).await);
    invalid(set(&state, &target, n[0], None, &[n[1]], &[n[1]], None).await);
}

#[tokio::test]
async fn more_than_fifty_dependencies_in_a_list_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let n = issues(&state, &target, 1).await;
    let many: Vec<u64> = (100..151).collect();
    let message = invalid(set(&state, &target, n[0], None, &many, &[], None).await);
    assert!(message.contains("50"), "{message}");
}

#[tokio::test]
async fn an_estimate_past_1000_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let n = issues(&state, &target, 1).await;
    invalid(set(&state, &target, n[0], None, &[], &[], Some(1001)).await);
    let _ = set(&state, &target, n[0], None, &[], &[], Some(1000)).await.unwrap();
    let _ = set(&state, &target, n[0], None, &[], &[], Some(0)).await.unwrap();
    assert_eq!(stored(&state, &target, n[0]).await.estimate, Some(0));
}

#[tokio::test]
async fn an_issue_stored_before_these_fields_loads_with_none_of_them() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let old = serde_json::json!({
        "number": 1,
        "title": "Old",
        "body": "",
        "status": "Open",
        "author": "alice",
        "assignees": [],
        "labels": [],
        "milestone": null,
        "created_at": "2025-01-01T00:00:00Z",
        "updated_at": "2025-01-01T00:00:00Z",
    });
    let _ = issues::issues_collection(&target.uid)
        .put(state.backend.as_ref(), &state.cipher, "1", &old, None)
        .await
        .unwrap();

    let issue = stored(&state, &target, 1).await;
    assert_eq!(issue.title, "Old");
    assert_eq!(issue.parent, None);
    assert!(issue.blocks.is_empty() && issue.blocked_by.is_empty());
    assert_eq!(issue.estimate, None);
}

#[test]
fn an_issue_without_relations_serializes_without_their_keys() {
    let value = serde_json::to_value(IssueMeta::default()).unwrap();
    for key in ["parent", "blocks", "blocked_by", "estimate"] {
        assert!(value.get(key).is_none(), "{key} written: {value}");
    }
}

#[tokio::test]
async fn blocks_writes_the_other_side_and_removing_it_clears_both() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let n = issues(&state, &target, 3).await;

    let _ = set(&state, &target, n[0], None, &[n[1]], &[n[2]], None).await.unwrap();
    assert_eq!(stored(&state, &target, n[0]).await.blocks, vec![n[1]]);
    assert_eq!(stored(&state, &target, n[1]).await.blocked_by, vec![n[0]]);
    assert_eq!(stored(&state, &target, n[2]).await.blocks, vec![n[0]]);

    let _ = set(&state, &target, n[0], None, &[], &[], None).await.unwrap();
    for number in &n {
        let issue = stored(&state, &target, *number).await;
        assert!(
            issue.blocks.is_empty() && issue.blocked_by.is_empty(),
            "#{number}: {issue:?}"
        );
    }
}

#[tokio::test]
async fn editing_the_other_side_keeps_the_pair_symmetric() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let n = issues(&state, &target, 2).await;

    let _ = set(&state, &target, n[1], None, &[], &[n[0]], None).await.unwrap();
    assert_eq!(stored(&state, &target, n[0]).await.blocks, vec![n[1]]);
    // Removed from the side that didn't add it.
    let _ = set(&state, &target, n[0], None, &[], &[], None).await.unwrap();
    assert!(stored(&state, &target, n[1]).await.blocked_by.is_empty());
}

/// What a crash between the two writes leaves behind, written by hand.
async fn one_sided(state: &TrackerState, target: &TrackerTarget, number: u64, blocks: Vec<u64>) {
    let (issue, etag) = issues::get_issue_unfiltered(state.backend.as_ref(), &state.cipher, &target.uid, number)
        .await
        .unwrap();
    let issue = IssueMeta {
        blocks,
        ..issue.unwrap()
    };
    let cas = issues::put_issue(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &issue,
        etag.as_deref(),
    )
    .await
    .unwrap();
    assert_eq!(cas, Cas::Ok);
}

#[tokio::test]
async fn saving_either_side_again_finishes_a_one_sided_pair() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let n = issues(&state, &target, 2).await;

    // A link whose mirror write never landed, finished from the other side by
    // re-saving what it now shows (the union: it is blocked by n[0]).
    one_sided(&state, &target, n[0], vec![n[1]]).await;
    let _ = set(&state, &target, n[1], None, &[], &[n[0]], None).await.unwrap();
    assert_eq!(stored(&state, &target, n[1]).await.blocked_by, vec![n[0]]);
    assert_eq!(stored(&state, &target, n[0]).await.blocks, vec![n[1]]);

    // An unlink whose mirror write never landed: n[1] still says blocked by
    // n[0]. Saving n[0] with nothing clears the leftover half.
    one_sided(&state, &target, n[0], Vec::new()).await;
    let _ = set(&state, &target, n[0], None, &[], &[], None).await.unwrap();
    assert!(stored(&state, &target, n[1]).await.blocked_by.is_empty());
}

#[tokio::test]
async fn linking_an_issue_whose_other_side_is_full_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let n = issues(&state, &target, 52).await;
    let _ = set(&state, &target, n[0], None, &[], &n[2..52], None).await.unwrap();
    assert_eq!(stored(&state, &target, n[0]).await.blocked_by.len(), 50);

    let message = invalid(set(&state, &target, n[1], None, &[n[0]], &[], None).await);
    assert!(message.contains(&format!("#{}", n[0])), "{message}");
    assert!(stored(&state, &target, n[1]).await.blocks.is_empty());
}

fn numbers(refs: &[IssueRef]) -> Vec<u64> {
    refs.iter().map(|r| r.number).collect()
}

#[tokio::test]
async fn relations_list_ancestors_root_first_and_children_lowest_first() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let n = issues(&state, &target, 4).await;
    let _ = set(&state, &target, n[1], Some(n[0]), &[], &[], None).await.unwrap();
    let _ = set(&state, &target, n[3], Some(n[1]), &[], &[], None).await.unwrap();
    let _ = set(&state, &target, n[2], Some(n[1]), &[], &[], None).await.unwrap();

    let leaf = relations(&state, &target, &Viewer::public(), n[3])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(numbers(&leaf.ancestors), vec![n[0], n[1]]);
    assert_eq!(leaf.ancestors[0].title, "Issue 0");
    let middle = relations(&state, &target, &Viewer::public(), n[1])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(numbers(&middle.children.issues), vec![n[2], n[3]]);
    assert!(!middle.children.partial);
    assert!(
        relations(&state, &target, &Viewer::public(), 99)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn more_than_a_hundred_children_are_cut_and_marked_partial() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let epic = issues(&state, &target, 1).await[0];
    for number in 2..=102 {
        let child = IssueMeta {
            number,
            title: format!("Child {number}"),
            parent: Some(epic),
            ..IssueMeta::default()
        };
        let _ = issues::put_issue(state.backend.as_ref(), &state.cipher, &target.uid, &child, None)
            .await
            .unwrap();
    }
    let epic = relations(&state, &target, &Viewer::public(), epic)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(epic.children.issues.len(), 100);
    assert_eq!(epic.children.issues[0].number, 2);
    assert!(epic.children.partial);
}

#[tokio::test]
async fn a_one_sided_pair_shows_from_both_sides() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let n = issues(&state, &target, 2).await;
    one_sided(&state, &target, n[0], vec![n[1]]).await;

    let blocker = relations(&state, &target, &Viewer::public(), n[0])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(numbers(&blocker.blocks), vec![n[1]]);
    let blocked = relations(&state, &target, &Viewer::public(), n[1])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(numbers(&blocked.blocked_by), vec![n[0]]);
}

#[tokio::test]
async fn a_blockers_status_follows_its_current_state() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let n = issues(&state, &target, 2).await;
    let _ = set(&state, &target, n[1], None, &[], &[n[0]], None).await.unwrap();

    let blocked = relations(&state, &target, &Viewer::public(), n[1])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(blocked.blocked_by[0].status, IssueStatus::Open);
    let _ = close(&state, &target, &Viewer::public(), n[0], "tester", Locale::En)
        .await
        .unwrap();
    let blocked = relations(&state, &target, &Viewer::public(), n[1])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(blocked.blocked_by[0].status, IssueStatus::Closed);
}

async fn seeded(state: &TrackerState, target: &TrackerTarget, number: u64, body: &str) {
    let issue = IssueMeta {
        number,
        title: format!("Issue {number}"),
        body: body.to_string(),
        ..IssueMeta::default()
    };
    let _ = issues::put_issue(state.backend.as_ref(), &state.cipher, &target.uid, &issue, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn mentioned_in_lists_bodies_that_reference_the_number_as_a_mention() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    seeded(&state, &target, 2, "the target, mentioning itself: #2").await;
    seeded(&state, &target, 3, "depends on #2.").await;
    seeded(&state, &target, 4, "#2").await;
    seeded(&state, &target, 5, "not a mention: abc#2, #20, #21").await;

    let target_issue = relations(&state, &target, &Viewer::public(), 2).await.unwrap().unwrap();
    assert_eq!(numbers(&target_issue.mentioned_in.issues), vec![4, 3]);
    assert!(!target_issue.mentioned_in.partial);
}

#[tokio::test]
async fn only_the_500_newest_bodies_are_scanned_and_the_cut_is_flagged() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    seeded(&state, &target, 1, "too old to be scanned: #501").await;
    seeded(&state, &target, 2, "see #501").await;
    for number in 3..=501 {
        seeded(&state, &target, number, "").await;
    }

    let newest = relations(&state, &target, &Viewer::public(), 501)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(numbers(&newest.mentioned_in.issues), vec![2]);
    assert!(newest.mentioned_in.partial);
}

#[tokio::test]
async fn a_merge_request_is_mentioned_by_bang_and_never_by_hash() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    seeded(&state, &target, 1, "fixed by !7, see also #1 and #3").await;
    seeded(&state, &target, 2, "not a mention: a!3, !30, ![img](x)").await;

    let mr = merge_request_mentions(&state, &target, &Viewer::public(), 7)
        .await
        .unwrap();
    assert_eq!(numbers(&mr.mentioned_in.issues), vec![1]);
    // `#3` names issue 3, so it is not a mention of merge request 3.
    assert!(
        merge_request_mentions(&state, &target, &Viewer::public(), 3)
            .await
            .unwrap()
            .mentioned_in
            .issues
            .is_empty()
    );
}
