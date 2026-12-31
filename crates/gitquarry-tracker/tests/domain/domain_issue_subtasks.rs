//! Subtasks: filing one under its parent, hanging an existing issue, and what
//! the parent's page is told about each.

use crate::common;

use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::issue::*;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_events::IssueEventKind;
use gitquarry_tracker::storage::issue_index;
use gitquarry_tracker::storage::issues::{IssueMeta, put_issue};
use gitquarry_wire::tracker::Viewer;
use s3db::Cas;

async fn file(
    state: &TrackerState,
    target: &TrackerTarget,
    kind: Option<&str>,
    parent: Option<u64>,
) -> anyhow::Result<IssueMeta> {
    let new = NewIssue {
        title: "One",
        body: "",
        author: "alice",
        fields: IssueFields { priority: None, kind },
        parent,
        ..NewIssue::default()
    };
    create_issue(state, target, &Viewer::public(), new, Locale::En).await
}

async fn reparent(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    parent: Option<u64>,
) -> anyhow::Result<Cas> {
    change(
        state,
        target,
        &Viewer::public(),
        number,
        "alice",
        IssueChange::SetParent(parent),
        Locale::En,
    )
    .await
}

fn refusal(error: anyhow::Error) -> String {
    match error.downcast::<DomainError>() {
        Ok(DomainError::Invalid(message)) => message,
        other => panic!("expected DomainError::Invalid, got {other:?}"),
    }
}

async fn children(state: &TrackerState, target: &TrackerTarget, number: u64) -> Vec<u64> {
    let around = relations(state, target, &Viewer::public(), number)
        .await
        .unwrap()
        .unwrap();
    around.children.issues.iter().map(|child| child.number).collect()
}

async fn wait_until_indexed(state: &TrackerState, target: &TrackerTarget) {
    for _ in 0..400 {
        let index = issue_index::read_state(state.backend.as_ref(), &target.uid)
            .await
            .unwrap();
        if index.trusted() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("the issue index was never built");
}

#[tokio::test]
async fn an_issue_is_filed_under_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let parent = file(&state, &target, Some("task"), None).await.unwrap().number;
    // Once with the parent's children still found by scan, once by index.
    let mut expected = Vec::new();
    for _ in 0..2 {
        let child = file(&state, &target, Some("subtask"), Some(parent)).await.unwrap();
        assert_eq!(child.parent, Some(parent));
        expected.push(child.number);
        assert_eq!(children(&state, &target, parent).await, expected);
        wait_until_indexed(&state, &target).await;
    }
}

#[tokio::test]
async fn a_new_issue_is_refused_a_parent_that_is_missing_or_not_above_it() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let parent = file(&state, &target, Some("task"), None).await.unwrap().number;

    let missing = refusal(file(&state, &target, None, Some(99)).await.unwrap_err());
    assert!(missing.contains("#99"), "{missing}");
    let level = refusal(file(&state, &target, Some("bug"), Some(parent)).await.unwrap_err());
    assert!(level.contains(&format!("#{parent} ")), "{level}");
    // The new issue has no number to be named by.
    assert_eq!(level.matches('#').count(), 1, "{level}");

    assert_eq!(list_unfiltered(&state, &target, None).await.unwrap().len(), 1);
}

#[tokio::test]
async fn an_existing_issue_is_hung_moved_and_taken_off_keeping_its_other_relations() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let first = file(&state, &target, Some("epic"), None).await.unwrap().number;
    let second = file(&state, &target, Some("epic"), None).await.unwrap().number;
    let child = file(&state, &target, Some("task"), None).await.unwrap().number;
    // Before the edit: one that finds no index starts its rebuild, which its
    // own write can make fail, and another isn't started for a minute.
    assert!(children(&state, &target, first).await.is_empty());
    wait_until_indexed(&state, &target).await;
    let edit = RelationsEdit {
        actor: "alice",
        is_moderator: true,
        parent: None,
        blocks: &[second],
        blocked_by: &[],
        estimate: Some(3),
    };
    let _ = edit_relations(&state, &target, &Viewer::public(), child, edit, Locale::En)
        .await
        .unwrap();

    assert_eq!(reparent(&state, &target, child, Some(first)).await.unwrap(), Cas::Ok);
    assert_eq!(children(&state, &target, first).await, [child]);
    assert_eq!(reparent(&state, &target, child, Some(second)).await.unwrap(), Cas::Ok);
    assert!(children(&state, &target, first).await.is_empty());
    assert_eq!(children(&state, &target, second).await, [child]);
    assert_eq!(reparent(&state, &target, child, None).await.unwrap(), Cas::Ok);
    assert!(children(&state, &target, second).await.is_empty());

    let stored = get_unfiltered(&state, &target, child).await.unwrap().unwrap();
    assert_eq!((stored.blocks, stored.estimate), (vec![second], Some(3)));
    let moves: Vec<_> = events::list(&state, &target, &Viewer::public(), child)
        .await
        .unwrap()
        .unwrap()
        .events
        .into_iter()
        .filter_map(|(_id, event)| match event.kind {
            IssueEventKind::ParentChanged { from, to } => Some((from, to)),
            _ => None,
        })
        .collect();
    assert_eq!(moves.len(), 3, "{moves:?}");
    for made in [(None, Some(first)), (Some(first), Some(second)), (Some(second), None)] {
        assert!(moves.contains(&made), "{moves:?}");
    }
}

#[tokio::test]
async fn hanging_an_issue_from_itself_a_descendant_or_a_missing_one_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let top = file(&state, &target, None, None).await.unwrap().number;
    let middle = file(&state, &target, None, Some(top)).await.unwrap().number;
    let bottom = file(&state, &target, None, Some(middle)).await.unwrap().number;
    for parent in [top, middle, bottom, 99] {
        refusal(reparent(&state, &target, top, Some(parent)).await.unwrap_err());
    }
    let task = file(&state, &target, Some("task"), None).await.unwrap().number;
    let bug = file(&state, &target, Some("bug"), None).await.unwrap().number;
    refusal(reparent(&state, &target, bug, Some(task)).await.unwrap_err());
    for number in [top, bug] {
        assert_eq!(
            get_unfiltered(&state, &target, number).await.unwrap().unwrap().parent,
            None
        );
    }
}

fn bare(number: u64, parent: Option<u64>) -> IssueMeta {
    IssueMeta {
        number,
        title: format!("issue {number}"),
        parent,
        ..IssueMeta::default()
    }
}

async fn put(state: &TrackerState, target: &TrackerTarget, issue: &IssueMeta) {
    let cas = put_issue(state.backend.as_ref(), &state.cipher, &target.uid, issue, None)
        .await
        .unwrap();
    assert_eq!(cas, Cas::Ok);
}

/// `(number, estimate, blocked, closed, total)` of each child of #1.
async fn rows(state: &TrackerState, target: &TrackerTarget) -> Vec<(u64, Option<u32>, Option<(bool, usize, usize)>)> {
    let around = relations(state, target, &Viewer::public(), 1).await.unwrap().unwrap();
    around
        .children
        .issues
        .into_iter()
        .map(|issue| {
            let child = issue.child.expect("a child carries its details");
            let around = child.around.map(|a| (a.blocked, a.closed, a.total));
            (issue.number, child.estimate, around)
        })
        .collect()
}

#[tokio::test]
async fn the_children_come_with_their_own_progress_and_whether_they_are_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    put(&state, &target, &bare(1, None)).await;
    let blocked = IssueMeta {
        estimate: Some(5),
        blocked_by: vec![7],
        ..bare(2, Some(1))
    };
    put(&state, &target, &blocked).await;
    for issue in [
        bare(3, Some(1)),
        bare(4, Some(1)),
        bare(5, Some(2)),
        bare(6, Some(2)),
        bare(7, None),
    ] {
        put(&state, &target, &issue).await;
    }
    // Only its own side of the pair says that it blocks #3.
    let one_sided = IssueMeta {
        blocks: vec![3],
        ..bare(8, None)
    };
    put(&state, &target, &one_sided).await;
    let _ = close(&state, &target, &Viewer::public(), 5, "alice", Locale::En)
        .await
        .unwrap();

    let open = [
        (2, Some(5), Some((true, 1, 2))),
        (3, None, Some((true, 0, 0))),
        (4, None, Some((false, 0, 0))),
    ];
    assert_eq!(rows(&state, &target).await, open, "by scan");
    wait_until_indexed(&state, &target).await;
    assert_eq!(rows(&state, &target).await, open, "by index");

    for blocker in [7, 8] {
        let _ = close(&state, &target, &Viewer::public(), blocker, "alice", Locale::En)
            .await
            .unwrap();
    }
    let blocked: Vec<_> = rows(&state, &target)
        .await
        .into_iter()
        .map(|(_, _, around)| around.unwrap().0)
        .collect();
    assert_eq!(blocked, [false, false, false], "a closed issue blocks nothing");
}

#[tokio::test]
async fn children_past_the_limit_are_listed_without_what_is_around_them() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    for number in 1..=3 {
        put(&state, &target, &bare(number, (number > 1).then_some(1))).await;
    }
    for number in 4..=253 {
        let parent = if number <= 153 { 2 } else { 3 };
        put(&state, &target, &bare(number, Some(parent))).await;
    }
    let expected = [(2, None, Some((false, 0, 150))), (3, None, None)];
    assert_eq!(rows(&state, &target).await, expected, "by scan");
    wait_until_indexed(&state, &target).await;
    assert_eq!(rows(&state, &target).await, expected, "by index");
}
