//! Reordering columns: the neighbor swap, its edges, and what travels with
//! a column.

use crate::{blank_board, common};

use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::board::*;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::board::CardRef;
use gitquarry_wire::tracker::{BoardColumnFields, PlacedBoardColumn, Viewer};

async fn names(state: &TrackerState, target: &TrackerTarget) -> Vec<String> {
    get(state, target, &Viewer::public())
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
    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::Note("n".to_string()),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    let _ = set_column_settings(&state, &target, 0, None, Some(3), Locale::En)
        .await
        .unwrap();

    let _ = move_column_down(&state, &target, 0, Locale::En).await.unwrap();
    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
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
    add_card(
        &state,
        &target,
        &Viewer::public(),
        1,
        CardRef::Note("n".to_string()),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();

    let _ = rename_column(&state, &target, 1, " renamed ", Locale::En)
        .await
        .unwrap();
    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    assert_eq!(board.columns[1].name, "renamed");
    assert_eq!(board.columns[1].cards.len(), 1);
}

fn column(name: &str) -> BoardColumnFields {
    BoardColumnFields {
        name: name.to_string(),
        bound_state: None,
        wip_limit: None,
    }
}

fn placed(from: impl Into<Option<usize>>, name: &str) -> PlacedBoardColumn {
    PlacedBoardColumn {
        from: from.into(),
        fields: column(name),
    }
}

#[tokio::test]
async fn columns_are_replaced_in_one_write_and_keep_their_cards() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    three(&state, &target).await;
    add_card(
        &state,
        &target,
        &Viewer::public(),
        2,
        CardRef::Note("n".to_string()),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    let seen = ["a", "b", "c"].map(column);

    let columns = vec![placed(2, "moved"), placed(0, "a"), placed(None, "new")];
    let cas = replace_columns(&state, &target, &Viewer::public(), &seen, columns, Locale::En)
        .await
        .unwrap();
    assert_eq!(cas, s3db::Cas::Ok);
    assert_eq!(names(&state, &target).await, ["moved", "a", "new"]);
    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    assert_eq!(board.columns[0].cards.len(), 1);
}

#[tokio::test]
async fn a_replacement_that_can_not_be_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    three(&state, &target).await;
    add_card(
        &state,
        &target,
        &Viewer::public(),
        2,
        CardRef::Note("n".to_string()),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    let seen = ["a", "b", "c"].map(column);
    let settings = |bound_state: Option<&str>, wip_limit: Option<u32>| PlacedBoardColumn {
        from: Some(2),
        fields: BoardColumnFields {
            bound_state: bound_state.map(str::to_string),
            wip_limit,
            ..column("c")
        },
    };
    for (what, columns) in [
        ("a column with a card left out", vec![placed(0, "a"), placed(1, "b")]),
        ("its cards twice", vec![placed(2, "c"), placed(2, "c")]),
        ("a column that isn't there", vec![placed(2, "c"), placed(3, "d")]),
        ("no name", vec![placed(2, " ")]),
        ("two lines", vec![placed(2, "c"), placed(None, "a\nb")]),
        ("no such state", vec![settings(Some("nowhere"), None)]),
        ("no such limit", vec![settings(None, Some(0))]),
        (
            "too many",
            (0..17).map(|at| placed((at == 0).then_some(2), "x")).collect(),
        ),
    ] {
        let err = replace_columns(&state, &target, &Viewer::public(), &seen, columns, Locale::En)
            .await
            .unwrap_err();
        let is_refusal = matches!(err.downcast_ref::<DomainError>(), Some(DomainError::Invalid(_)));
        assert!(is_refusal, "{what}: {err:#}");
    }
    let stale = ["a", "b"].map(column);
    let err = replace_columns(
        &state,
        &target,
        &Viewer::public(),
        &stale,
        vec![placed(0, "x")],
        Locale::En,
    )
    .await
    .unwrap_err();
    let is_conflict = matches!(err.downcast_ref::<DomainError>(), Some(DomainError::Conflict(_)));
    assert!(is_conflict, "{err:#}");
    assert_eq!(names(&state, &target).await, ["a", "b", "c"]);
}
