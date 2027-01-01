//! Board columns bound to a workflow state: the setting, how moving or
//! adding an issue card into a bound column moves the issue, and how a
//! board stored before the field existed still reads.

use crate::{blank_board, common};

use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::board::*;
use gitquarry_tracker::domain::{issue, milestone};
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::REPOS_PREFIX;
use gitquarry_tracker::storage::board::{BoardCard, CardRef};
use gitquarry_tracker::storage::issues::IssueStatus;
use gitquarry_wire::tracker::Viewer;
use s3db::{Cas, Collection};

const WORKFLOW: &[(&str, bool)] = &[("todo", false), ("doing", false), ("done", true)];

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

fn board_collection(target: &TrackerTarget) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{}/board", target.uid))
}

async fn bound_state_of(state: &TrackerState, target: &TrackerTarget, column: usize) -> Option<String> {
    get(state, target, &Viewer::public()).await.unwrap().0.columns[column]
        .bound_state
        .clone()
}

#[tokio::test]
async fn a_column_binds_to_a_workflow_state_and_unbinds_again() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    blank_board(&state, &target).await;
    let _ = add_column(&state, &target, "In progress").await.unwrap();

    let cas = set_column_settings(&state, &target, 0, Some("doing"), None, Locale::En)
        .await
        .unwrap();
    assert_eq!(cas, Cas::Ok);
    assert_eq!(bound_state_of(&state, &target, 0).await.as_deref(), Some("doing"));

    let _ = set_column_settings(&state, &target, 0, None, None, Locale::En)
        .await
        .unwrap();
    assert_eq!(bound_state_of(&state, &target, 0).await, None);
}

#[tokio::test]
async fn binding_to_a_state_the_repo_does_not_have_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    blank_board(&state, &target).await;
    let _ = add_column(&state, &target, "Closed").await.unwrap();

    let err = set_column_settings(&state, &target, 0, Some("closed"), None, Locale::En)
        .await
        .unwrap_err();
    assert!(
        matches!(err.downcast_ref::<DomainError>(), Some(DomainError::Invalid(_))),
        "{err:#}"
    );
    assert_eq!(bound_state_of(&state, &target, 0).await, None);
}

#[tokio::test]
async fn settings_for_a_column_that_does_not_exist_are_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let err = set_column_settings(&state, &target, 3, None, None, Locale::En)
        .await
        .unwrap_err();
    assert!(
        matches!(err.downcast_ref::<DomainError>(), Some(DomainError::NotFound(_))),
        "{err:#}"
    );
}

/// A board written before columns had settings: no `bound_state` key at all.
#[tokio::test]
async fn a_board_stored_before_column_settings_still_loads_and_moves_cards() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let old = serde_json::json!({
        "columns": [
            { "name": "todo", "cards": [ { "id": 0, "card": { "Note": "write docs" } } ] },
            { "name": "done", "cards": [] }
        ],
        "next_card_id": 1
    });
    let _ = board_collection(&target)
        .put(state.backend.as_ref(), &state.cipher, "board", &old, None)
        .await
        .unwrap();

    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    assert_eq!(board.columns.len(), 2);
    assert!(board.columns.iter().all(|c| c.bound_state.is_none()));
    assert_eq!(board.columns[0].cards[0].card, CardRef::Note("write docs".to_string()));

    move_card_to_column(&state, &target, &Viewer::public(), 0, 1, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(
        get(&state, &target, &Viewer::public()).await.unwrap().0.columns[1]
            .cards
            .len(),
        1
    );
}

/// What an older tracker binary reads back: an unbound column is stored
/// without the new key, exactly as before.
#[tokio::test]
async fn an_unbound_column_is_stored_without_the_bound_state_key() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    blank_board(&state, &target).await;
    let _ = add_column(&state, &target, "todo").await.unwrap();
    let _ = add_column(&state, &target, "doing").await.unwrap();
    let _ = set_column_settings(&state, &target, 1, Some("doing"), None, Locale::En)
        .await
        .unwrap();

    let (raw, _etag) = board_collection(&target)
        .get::<serde_json::Value>(state.backend.as_ref(), &state.cipher, "board")
        .await
        .unwrap();
    let raw = raw.unwrap();
    assert!(raw["columns"][0].get("bound_state").is_none(), "{raw}");
    assert_eq!(raw["columns"][1]["bound_state"], "doing", "{raw}");
}

async fn state_of(state: &TrackerState, target: &TrackerTarget, number: u64) -> String {
    issue::get_unfiltered(state, target, number)
        .await
        .unwrap()
        .unwrap()
        .state_id()
        .to_string()
}

async fn column_of(state: &TrackerState, target: &TrackerTarget, card_id: u64) -> usize {
    let (board, _etag) = get(state, target, &Viewer::public()).await.unwrap();
    board
        .columns
        .iter()
        .position(|c| c.cards.iter().any(|card| card.id == card_id))
        .unwrap()
}

/// Columns `todo` (unbound), `doing` and `done`, the last two bound to the
/// states of the same name, and one issue card in `todo`.
async fn bound_board(state: &TrackerState, target: &TrackerTarget) -> u64 {
    blank_board(state, target).await;
    for name in ["todo", "doing", "done"] {
        let _ = add_column(state, target, name).await.unwrap();
    }
    let _ = set_column_settings(state, target, 1, Some("doing"), None, Locale::En)
        .await
        .unwrap();
    let _ = set_column_settings(state, target, 2, Some("done"), None, Locale::En)
        .await
        .unwrap();
    let number = issue::create(state, target, "Bug", "b", "alice").await.unwrap().number;
    add_card(
        state,
        target,
        &Viewer::public(),
        0,
        CardRef::Issue(number),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    number
}

#[tokio::test]
async fn moving_an_issue_card_into_a_bound_column_transitions_the_issue() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    let number = bound_board(&state, &target).await;
    let m = milestone::create(&state, &target, "v1", "", "", "")
        .await
        .unwrap()
        .number;
    let edit = issue::IssueEdit {
        actor: "alice",
        title: "Bug",
        body: "b",
        labels_csv: "",
        assignees_csv: "",
        expected_version: None,
        milestone: Some(m),
        fields: Default::default(),
    };
    let _ = issue::edit(&state, &target, &Viewer::public(), number, edit, Locale::En)
        .await
        .unwrap();
    assert_eq!(state_of(&state, &target, number).await, "todo");

    assert_eq!(
        move_card_to_column(&state, &target, &Viewer::public(), 0, 1, "alice", Locale::En)
            .await
            .unwrap()
            .cas,
        Cas::Ok
    );
    assert_eq!(column_of(&state, &target, 0).await, 1);
    assert_eq!(state_of(&state, &target, number).await, "doing");

    move_card_to_column(&state, &target, &Viewer::public(), 0, 2, "alice", Locale::En)
        .await
        .unwrap();
    let closed = issue::get_unfiltered(&state, &target, number).await.unwrap().unwrap();
    assert_eq!(closed.state_id(), "done");
    assert_eq!(closed.status, IssueStatus::Closed);
    let m = milestone::get(&state, &target, m).await.unwrap().unwrap();
    assert_eq!((m.open_issues, m.closed_issues), (0, 1));
}

#[tokio::test]
async fn moving_into_an_unbound_column_leaves_the_issue_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    let number = bound_board(&state, &target).await;
    move_card_to_column(&state, &target, &Viewer::public(), 0, 1, "alice", Locale::En)
        .await
        .unwrap();

    move_card_to_column(&state, &target, &Viewer::public(), 0, 0, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(column_of(&state, &target, 0).await, 0);
    assert_eq!(state_of(&state, &target, number).await, "doing");
}

#[tokio::test]
async fn an_issue_already_in_the_bound_state_just_moves() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    let number = bound_board(&state, &target).await;
    let _ = issue::transition(&state, &target, &Viewer::public(), number, "doing", "alice", Locale::En)
        .await
        .unwrap();

    move_card_to_column(&state, &target, &Viewer::public(), 0, 1, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(column_of(&state, &target, 0).await, 1);
    assert_eq!(state_of(&state, &target, number).await, "doing");
}

#[tokio::test]
async fn a_note_card_moves_into_a_bound_column_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    let number = bound_board(&state, &target).await;
    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::Note("ship it".to_string()),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();

    move_card_to_column(&state, &target, &Viewer::public(), 1, 2, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(column_of(&state, &target, 1).await, 2);
    assert_eq!(state_of(&state, &target, number).await, "todo");
}

#[tokio::test]
async fn adding_an_issue_card_to_a_bound_column_transitions_the_issue() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    bound_board(&state, &target).await;
    let other = issue::create(&state, &target, "Other", "b", "alice")
        .await
        .unwrap()
        .number;

    add_card(
        &state,
        &target,
        &Viewer::public(),
        1,
        CardRef::Issue(other),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(state_of(&state, &target, other).await, "doing");
}

/// A card whose issue is gone can't be transitioned, so it can't enter a
/// bound column; it still moves between unbound ones.
#[tokio::test]
async fn a_refused_transition_leaves_the_card_where_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    blank_board(&state, &target).await;
    let _ = add_column(&state, &target, "todo").await.unwrap();
    let _ = add_column(&state, &target, "doing").await.unwrap();
    let _ = set_column_settings(&state, &target, 1, Some("doing"), None, Locale::En)
        .await
        .unwrap();
    let (mut board, etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    board.columns[0].cards.push(BoardCard {
        id: 0,
        card: CardRef::Issue(999),
    });
    board.next_card_id = 1;
    let _ = gitquarry_tracker::storage::board::put_board(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &board,
        etag.as_deref(),
    )
    .await
    .unwrap();

    let err = move_card_to_column(&state, &target, &Viewer::public(), 0, 1, "alice", Locale::En)
        .await
        .unwrap_err();
    assert!(
        matches!(err.downcast_ref::<DomainError>(), Some(DomainError::NotFound(_))),
        "{err:#}"
    );
    assert_eq!(column_of(&state, &target, 0).await, 0);
}

#[tokio::test]
async fn a_column_bound_to_a_deleted_state_acts_unbound() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    let number = bound_board(&state, &target).await;
    set_workflow(&fake, &[("todo", false), ("done", true)]);

    move_card_to_column(&state, &target, &Viewer::public(), 0, 1, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(column_of(&state, &target, 0).await, 1);
    assert_eq!(state_of(&state, &target, number).await, "todo");
    assert_eq!(bound_state_of(&state, &target, 1).await.as_deref(), Some("doing"));
}

#[tokio::test]
async fn a_wip_limit_outside_one_to_999_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let _ = add_column(&state, &target, "doing").await.unwrap();
    for bad in [0, 1000] {
        let err = set_column_settings(&state, &target, 0, None, Some(bad), Locale::En)
            .await
            .unwrap_err();
        assert!(
            matches!(err.downcast_ref::<DomainError>(), Some(DomainError::Invalid(_))),
            "{bad}: {err:#}"
        );
    }
    let _ = set_column_settings(&state, &target, 0, None, Some(999), Locale::En)
        .await
        .unwrap();
    assert_eq!(
        get(&state, &target, &Viewer::public()).await.unwrap().0.columns[0].wip_limit,
        Some(999)
    );
    let _ = set_column_settings(&state, &target, 0, None, None, Locale::En)
        .await
        .unwrap();
    assert_eq!(
        get(&state, &target, &Viewer::public()).await.unwrap().0.columns[0].wip_limit,
        None
    );
}

#[tokio::test]
async fn a_wip_limit_never_refuses_a_card() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let _ = add_column(&state, &target, "todo").await.unwrap();
    let _ = add_column(&state, &target, "doing").await.unwrap();
    let _ = set_column_settings(&state, &target, 1, None, Some(1), Locale::En)
        .await
        .unwrap();
    for text in ["a", "b"] {
        add_card(
            &state,
            &target,
            &Viewer::public(),
            0,
            CardRef::Note(text.to_string()),
            "alice",
            Locale::En,
        )
        .await
        .unwrap();
    }
    add_card(
        &state,
        &target,
        &Viewer::public(),
        1,
        CardRef::Note("c".to_string()),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    move_card_to_column(&state, &target, &Viewer::public(), 0, 1, "alice", Locale::En)
        .await
        .unwrap();
    move_card_to_column(&state, &target, &Viewer::public(), 1, 1, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(
        get(&state, &target, &Viewer::public()).await.unwrap().0.columns[1]
            .cards
            .len(),
        3
    );
}

#[tokio::test]
async fn a_move_reports_the_transition_it_caused_and_only_that() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    let number = bound_board(&state, &target).await;

    let moved = move_card_to_column(&state, &target, &Viewer::public(), 0, 1, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(
        moved.transition,
        Some(IssueTransition {
            number,
            state: "doing".to_string()
        })
    );

    // Back to the unbound column, then into the bound one with the issue
    // already in its state: the card moves, the issue doesn't.
    let back = move_card_to_column(&state, &target, &Viewer::public(), 0, 0, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(back.transition, None);
    let again = move_card_to_column(&state, &target, &Viewer::public(), 0, 1, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(again.transition, None);
}

#[tokio::test]
async fn moving_a_note_into_a_bound_column_reports_no_transition() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    bound_board(&state, &target).await;
    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::Note("ship it".to_string()),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();

    let moved = move_card_to_column(&state, &target, &Viewer::public(), 1, 1, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(moved.transition, None);
}

#[tokio::test]
async fn adding_an_issue_card_reports_the_transition_it_caused_and_only_that() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    bound_board(&state, &target).await;
    let other = issue::create(&state, &target, "Other", "b", "alice")
        .await
        .unwrap()
        .number;
    let unbound = issue::create(&state, &target, "Third", "b", "alice")
        .await
        .unwrap()
        .number;

    let added = add_card(
        &state,
        &target,
        &Viewer::public(),
        1,
        CardRef::Issue(other),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(
        added.transition,
        Some(IssueTransition {
            number: other,
            state: "doing".to_string()
        })
    );

    let plain = add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::Issue(unbound),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(plain.transition, None);

    let note = add_card(
        &state,
        &target,
        &Viewer::public(),
        1,
        CardRef::Note("ship it".to_string()),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(note.transition, None);
}

#[tokio::test]
async fn adding_an_issue_already_in_the_bound_state_reports_no_transition() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    bound_board(&state, &target).await;
    let other = issue::create(&state, &target, "Other", "b", "alice")
        .await
        .unwrap()
        .number;
    let _ = issue::transition(&state, &target, &Viewer::public(), other, "doing", "alice", Locale::En)
        .await
        .unwrap();

    let added = add_card(
        &state,
        &target,
        &Viewer::public(),
        1,
        CardRef::Issue(other),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(added.transition, None);
}

#[tokio::test]
async fn on_a_new_board_done_closes_the_issue_and_moving_it_back_reopens_it() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let number = issue::create(&state, &target, "Bug", "b", "alice")
        .await
        .unwrap()
        .number;
    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::Issue(number),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    assert_eq!(state_of(&state, &target, number).await, "open");

    move_card_to_column(&state, &target, &Viewer::public(), 0, 3, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(state_of(&state, &target, number).await, "closed");

    move_card_to_column(&state, &target, &Viewer::public(), 0, 2, "alice", Locale::En)
        .await
        .unwrap();
    assert_eq!(column_of(&state, &target, 0).await, 2);
    assert_eq!(state_of(&state, &target, number).await, "open");
}
