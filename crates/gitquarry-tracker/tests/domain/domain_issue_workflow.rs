//! `domain::issue::transition` and the open/closed every other consumer
//! derives from a repo's workflow states.

use crate::common;

use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::issue::*;
use gitquarry_tracker::domain::milestone;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::issue_events::IssueEventKind;
use gitquarry_tracker::storage::issues::{CloseReason, IssueStatus};
use gitquarry_wire::tracker::Viewer;
use s3db::Cas;

const WORKFLOW: &[(&str, bool)] = &[("todo", false), ("doing", false), ("done", true), ("wont-fix", true)];

fn set_workflow(fake: &common::FakeCore, states: &[(&str, bool)]) {
    *fake.workflow_states.lock().unwrap() = states
        .iter()
        .map(|(id, terminal)| gitquarry_wire::tracker::WorkflowState {
            id: (*id).to_string(),
            name: id.to_uppercase(),
            terminal: *terminal,
        })
        .collect();
}

async fn counts(state: &TrackerState, target: &TrackerTarget, number: u64) -> (u32, u32) {
    let m = milestone::get(state, target, number).await.unwrap().unwrap();
    (m.open_issues, m.closed_issues)
}

async fn state_of(state: &TrackerState, target: &TrackerTarget, number: u64) -> String {
    get_unfiltered(state, target, number)
        .await
        .unwrap()
        .unwrap()
        .state_id()
        .to_string()
}

/// One issue on a milestone, in a repo using [`WORKFLOW`].
async fn issue_on_a_milestone(state: &TrackerState, target: &TrackerTarget) -> (u64, u64) {
    let m = milestone::create(state, target, "v1.0", "", "", "").await.unwrap();
    let issue = create(state, target, "Bug", "b", "alice").await.unwrap();
    let edit = IssueEdit {
        actor: "alice",
        title: "Bug",
        body: "b",
        labels_csv: "",
        assignees_csv: "",
        expected_version: None,
        milestone: Some(m.number),
        fields: Default::default(),
    };
    assert_eq!(
        edit_issue(state, target, issue.number, edit).await,
        Cas::Ok,
        "assigning the milestone"
    );
    (issue.number, m.number)
}

async fn edit_issue(state: &TrackerState, target: &TrackerTarget, number: u64, e: IssueEdit<'_>) -> Cas {
    edit(state, target, &Viewer::public(), number, e, Locale::En)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_default_workflow_keeps_open_and_closed_as_they_were() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    assert_eq!(issue.state_id(), "open");

    let _ = close(&state, &target, &Viewer::public(), issue.number, "alice", Locale::En)
        .await
        .unwrap();
    let closed = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!(closed.state_id(), "closed");
    assert_eq!(closed.status, IssueStatus::Closed);
    assert_eq!(closed.closed_by.as_deref(), Some("alice"));
    assert!(closed.closed_at.is_some());

    let _ = reopen(&state, &target, &Viewer::public(), issue.number, "alice", Locale::En)
        .await
        .unwrap();
    let reopened = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!(reopened.closed_by, None);
    assert_eq!(reopened.closed_at, None);
    assert_eq!(state_of(&state, &target, issue.number).await, "open");
}

#[tokio::test]
async fn a_new_issue_starts_in_the_first_non_terminal_state() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, &[("done", true), ("triage", false), ("todo", false)]);
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    assert_eq!(issue.state_id(), "triage");
}

#[tokio::test]
async fn a_transition_to_a_state_the_repo_does_not_have_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    let err = transition(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "closed",
        "alice",
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err.downcast_ref::<DomainError>(), Some(DomainError::Invalid(_))),
        "{err:#}"
    );
    assert_eq!(state_of(&state, &target, issue.number).await, "todo");
}

#[tokio::test]
async fn a_transition_to_the_state_the_issue_is_already_in_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    assert!(
        transition(
            &state,
            &target,
            &Viewer::public(),
            issue.number,
            "todo",
            "alice",
            Locale::En
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn a_transition_into_a_terminal_state_closes_the_issue_and_moves_its_milestone_counts() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    let (number, m) = issue_on_a_milestone(&state, &target).await;
    assert_eq!(counts(&state, &target, m).await, (1, 0));

    let cas = transition(
        &state,
        &target,
        &Viewer::public(),
        number,
        "wont-fix",
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(cas, Cas::Ok);
    let issue = get_unfiltered(&state, &target, number).await.unwrap().unwrap();
    assert_eq!(issue.state_id(), "wont-fix");
    assert_eq!(issue.status, IssueStatus::Closed);
    assert_eq!(counts(&state, &target, m).await, (0, 1));
    assert_eq!(
        list_unfiltered(&state, &target, Some(IssueStatus::Closed))
            .await
            .unwrap()
            .len(),
        1
    );

    // Terminal to terminal: still closed, nothing to count.
    let _ = transition(&state, &target, &Viewer::public(), number, "done", "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(counts(&state, &target, m).await, (0, 1));

    let _ = transition(&state, &target, &Viewer::public(), number, "doing", "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(counts(&state, &target, m).await, (1, 0));
    assert_eq!(
        list_unfiltered(&state, &target, Some(IssueStatus::Open))
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn moving_between_two_open_states_leaves_milestone_counts_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    let (number, m) = issue_on_a_milestone(&state, &target).await;

    let _ = transition(&state, &target, &Viewer::public(), number, "doing", "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(counts(&state, &target, m).await, (1, 0));
}

#[tokio::test]
async fn close_and_reopen_use_the_first_terminal_and_first_open_state() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let _ = transition(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "doing",
        "alice",
        Locale::En,
    )
    .await
    .unwrap();

    let _ = close(&state, &target, &Viewer::public(), issue.number, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(state_of(&state, &target, issue.number).await, "done");
    assert!(
        close(&state, &target, &Viewer::public(), issue.number, "alice", Locale::En)
            .await
            .is_err()
    );

    let _ = reopen(&state, &target, &Viewer::public(), issue.number, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(state_of(&state, &target, issue.number).await, "todo");
}

#[tokio::test]
async fn a_closing_keyword_closes_an_issue_in_a_custom_open_state() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let _ = transition(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "doing",
        "alice",
        Locale::En,
    )
    .await
    .unwrap();

    close_referenced_by_merge_request(&state, &target, 7, "Fixes #1", "", "alice", Locale::En)
        .await
        .unwrap();
    let closed = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!(closed.state_id(), "done");
    assert_eq!(closed.status, IssueStatus::Closed);
    assert_eq!(closed.closed_by.as_deref(), Some("!7"));
    assert!(closed.closed_at.is_some());
}

/// What closed the issue is the close reason and one
/// `ClosedByMergeRequest` event, not a comment in the thread.
#[tokio::test]
async fn the_auto_close_records_the_merge_request_as_reason_and_event_not_a_comment() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();

    close_referenced_by_merge_request(&state, &target, 12, "Fixes #1", "", "alice", Locale::En)
        .await
        .unwrap();
    assert!(
        list_comments_unfiltered(&state, &target, issue.number)
            .await
            .unwrap()
            .is_empty()
    );
    let closed = get_unfiltered(&state, &target, issue.number).await.unwrap().unwrap();
    assert_eq!(closed.close_reason, Some(CloseReason::MergeRequest { number: 12 }));
    let listed = events::list(&state, &target, &Viewer::public(), issue.number)
        .await
        .unwrap()
        .unwrap()
        .events;
    let kinds: Vec<_> = listed.into_iter().map(|(_id, event)| event.kind).collect();
    assert_eq!(kinds, [IssueEventKind::ClosedByMergeRequest { number: 12 }]);
}

/// Each move is one event, named by whether it crossed between open and
/// terminal; a close by hand is the `Manual` reason, cleared on reopen.
#[tokio::test]
async fn each_move_records_one_event_and_a_close_by_hand_is_manual() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    let number = create(&state, &target, "Bug", "b", "alice").await.unwrap().number;

    let _ = transition(&state, &target, &Viewer::public(), number, "doing", "alice", Locale::En)
        .await
        .unwrap();
    let _ = close(&state, &target, &Viewer::public(), number, "alice", Locale::En)
        .await
        .unwrap();
    let closed = get_unfiltered(&state, &target, number).await.unwrap().unwrap();
    assert_eq!(closed.close_reason, Some(CloseReason::Manual));
    let _ = transition(
        &state,
        &target,
        &Viewer::public(),
        number,
        "wont-fix",
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    let _ = reopen(&state, &target, &Viewer::public(), number, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(
        get_unfiltered(&state, &target, number)
            .await
            .unwrap()
            .unwrap()
            .close_reason,
        None
    );

    let listed = events::list(&state, &target, &Viewer::public(), number)
        .await
        .unwrap()
        .unwrap()
        .events;
    let kinds: Vec<_> = listed.into_iter().map(|(_id, event)| event.kind).collect();
    assert_eq!(
        kinds,
        [
            IssueEventKind::StateChanged {
                from: "todo".to_string(),
                to: "doing".to_string()
            },
            IssueEventKind::Closed {
                state: "done".to_string()
            },
            IssueEventKind::StateChanged {
                from: "done".to_string(),
                to: "wont-fix".to_string()
            },
            IssueEventKind::Reopened {
                state: "todo".to_string()
            },
        ]
    );
}

#[test]
fn an_issue_stored_before_close_reasons_reads_without_one() {
    let old: gitquarry_tracker::storage::issues::IssueMeta =
        serde_json::from_str(r#"{"number":1,"state":"closed","closed_by":"!3"}"#).unwrap();
    assert_eq!(old.close_reason, None);
    let newer: gitquarry_tracker::storage::issues::IssueMeta =
        serde_json::from_str(r#"{"number":1,"close_reason":{"type":"duplicate","of":2}}"#).unwrap();
    assert_eq!(newer.close_reason, Some(CloseReason::Unknown));
}

/// A state deleted while an issue still pointed at it (the settings page
/// refuses that, but a transition can race the save) reads as open, never
/// as an error.
#[tokio::test]
async fn an_issue_in_a_deleted_state_is_listed_as_open() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    let issue = create(&state, &target, "Bug", "b", "alice").await.unwrap();
    let _ = transition(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "wont-fix",
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    set_workflow(&fake, &[("todo", false), ("done", true)]);

    let open = list_unfiltered(&state, &target, Some(IssueStatus::Open)).await.unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].state_id(), "wont-fix");
    let _ = transition(
        &state,
        &target,
        &Viewer::public(),
        issue.number,
        "done",
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
}
