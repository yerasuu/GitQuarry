//! Board columns bound to a workflow state: the setting itself, and how a
//! board stored before the field existed still reads.

mod common;

use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::board::*;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::REPOS_PREFIX;
use gitquarry_tracker::storage::board::CardRef;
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
    get(state, target).await.unwrap().0.columns[column].bound_state.clone()
}

#[tokio::test]
async fn a_column_binds_to_a_workflow_state_and_unbinds_again() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    add_column(&state, &target, "In progress").await.unwrap();

    let cas = set_column_settings(&state, &target, 0, Some("doing"), Locale::En)
        .await
        .unwrap();
    assert_eq!(cas, Cas::Ok);
    assert_eq!(bound_state_of(&state, &target, 0).await.as_deref(), Some("doing"));

    set_column_settings(&state, &target, 0, None, Locale::En).await.unwrap();
    assert_eq!(bound_state_of(&state, &target, 0).await, None);
}

#[tokio::test]
async fn binding_to_a_state_the_repo_does_not_have_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    add_column(&state, &target, "Closed").await.unwrap();

    let err = set_column_settings(&state, &target, 0, Some("closed"), Locale::En)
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
    let err = set_column_settings(&state, &target, 3, None, Locale::En)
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
    board_collection(&target)
        .put(state.backend.as_ref(), &state.cipher, "board", &old, None)
        .await
        .unwrap();

    let (board, _etag) = get(&state, &target).await.unwrap();
    assert_eq!(board.columns.len(), 2);
    assert!(board.columns.iter().all(|c| c.bound_state.is_none()));
    assert_eq!(board.columns[0].cards[0].card, CardRef::Note("write docs".to_string()));

    move_card_to_column(&state, &target, 0, 1, Locale::En).await.unwrap();
    assert_eq!(get(&state, &target).await.unwrap().0.columns[1].cards.len(), 1);
}

/// What an older tracker binary reads back: an unbound column is stored
/// without the new key, exactly as before.
#[tokio::test]
async fn an_unbound_column_is_stored_without_the_bound_state_key() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    set_workflow(&fake, WORKFLOW);
    let target = test_target();
    add_column(&state, &target, "todo").await.unwrap();
    add_column(&state, &target, "doing").await.unwrap();
    set_column_settings(&state, &target, 1, Some("doing"), Locale::En)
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
