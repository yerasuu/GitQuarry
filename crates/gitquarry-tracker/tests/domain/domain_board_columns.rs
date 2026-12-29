//! Reordering columns: the neighbor swap, its edges, and what travels with
//! a column.

use crate::{blank_board, common};

use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::board::*;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::board::CardRef;

async fn names(state: &TrackerState, target: &TrackerTarget) -> Vec<String> {
    get(state, target)
        .await
        .unwrap()
        .0
        .columns
        .into_iter()
        .map(|c| c.name)
        .collect()
}

async fn three(state: &TrackerState, target: &TrackerTarget) {
    blank_board(state, target).await;
    for name in ["a", "b", "c"] {
        let _ = add_column(state, target, name).await.unwrap();
    }
}

#[tokio::test]
async fn a_column_swaps_with_its_neighbor_up_and_down() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    three(&state, &target).await;

    let _ = move_column_down(&state, &target, 0, Locale::En).await.unwrap();
    assert_eq!(names(&state, &target).await, ["b", "a", "c"]);
    let _ = move_column_up(&state, &target, 2, Locale::En).await.unwrap();
    assert_eq!(names(&state, &target).await, ["b", "c", "a"]);
}

#[tokio::test]
async fn moving_past_either_end_changes_nothing_and_is_not_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    three(&state, &target).await;

    let _ = move_column_up(&state, &target, 0, Locale::En).await.unwrap();
    let _ = move_column_down(&state, &target, 2, Locale::En).await.unwrap();
    assert_eq!(names(&state, &target).await, ["a", "b", "c"]);
}

#[tokio::test]
async fn a_column_that_does_not_exist_is_not_found_even_at_the_edge() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    three(&state, &target).await;

    for result in [
        move_column_up(&state, &target, 3, Locale::En).await,
        move_column_down(&state, &target, 9, Locale::En).await,
    ] {
        let err = result.unwrap_err();
        assert!(
            matches!(err.downcast_ref::<DomainError>(), Some(DomainError::NotFound(_))),
            "{err:#}"
        );
    }
}

#[tokio::test]
async fn cards_and_settings_travel_with_their_column() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    three(&state, &target).await;
    add_card(&state, &target, 0, CardRef::Note("n".to_string()), "alice", Locale::En)
        .await
        .unwrap();
    let _ = set_column_settings(&state, &target, 0, None, Some(3), Locale::En)
        .await
        .unwrap();

    let _ = move_column_down(&state, &target, 0, Locale::En).await.unwrap();
    let (board, _etag) = get(&state, &target).await.unwrap();
    assert_eq!(board.columns[1].name, "a");
    assert_eq!(board.columns[1].wip_limit, Some(3));
    assert_eq!(board.columns[1].cards.len(), 1);
    assert!(board.columns[0].cards.is_empty());
}

#[tokio::test]
async fn a_column_renames_and_keeps_its_cards() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    three(&state, &target).await;
    add_card(&state, &target, 1, CardRef::Note("n".to_string()), "alice", Locale::En)
        .await
        .unwrap();

    let _ = rename_column(&state, &target, 1, " renamed ", Locale::En)
        .await
        .unwrap();
    let (board, _etag) = get(&state, &target).await.unwrap();
    assert_eq!(board.columns[1].name, "renamed");
    assert_eq!(board.columns[1].cards.len(), 1);
}
