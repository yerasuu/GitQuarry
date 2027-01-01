//! The same issue or MR can be on a board once; notes are freeform and
//! repeat as they like; a board that already holds duplicates still reads.

use crate::{blank_board, common};

use common::{test_state, test_target};
use gitquarry_i18n::Locale;
use gitquarry_tracker::domain::DomainError;
use gitquarry_tracker::domain::board::*;
use gitquarry_tracker::domain::issue;
use gitquarry_tracker::storage::board::{self, Board, BoardCard, BoardColumn, CardRef};
use gitquarry_wire::tracker::Viewer;

fn is_invalid(err: &anyhow::Error) -> bool {
    matches!(err.downcast_ref::<DomainError>(), Some(DomainError::Invalid(_)))
}

#[tokio::test]
async fn the_same_issue_is_refused_on_the_same_board_in_any_column() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let _ = add_column(&state, &target, "todo").await.unwrap();
    let _ = add_column(&state, &target, "done").await.unwrap();
    let number = issue::create(&state, &target, "bug", "b", "alice")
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

    for column in [0, 1] {
        let err = add_card(
            &state,
            &target,
            &Viewer::public(),
            column,
            CardRef::Issue(number),
            "alice",
            Locale::En,
        )
        .await
        .unwrap_err();
        assert!(is_invalid(&err), "{err:#}");
        assert!(err.to_string().contains("already on the board"), "{err:#}");
    }
    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    assert_eq!(board.columns.iter().map(|c| c.cards.len()).sum::<usize>(), 1);
    assert_eq!(board.next_card_id, 1);
}

#[tokio::test]
async fn the_same_merge_request_is_refused_but_another_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    fake.merge_requests.lock().unwrap().extend([7, 8]);
    let _ = add_column(&state, &target, "todo").await.unwrap();
    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::MergeRequest(7),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();

    let err = add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::MergeRequest(7),
        "alice",
        Locale::En,
    )
    .await
    .unwrap_err();
    assert!(is_invalid(&err), "{err:#}");
    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::MergeRequest(8),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
}

/// An issue and an MR with the same number are different things.
#[tokio::test]
async fn an_issue_and_a_merge_request_with_one_number_do_not_clash() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let number = issue::create(&state, &target, "bug", "b", "alice")
        .await
        .unwrap()
        .number;
    fake.merge_requests.lock().unwrap().insert(number);
    let _ = add_column(&state, &target, "todo").await.unwrap();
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
    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::MergeRequest(number),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn notes_are_not_deduplicated() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let _ = add_column(&state, &target, "todo").await.unwrap();
    for _ in 0..2 {
        add_card(
            &state,
            &target,
            &Viewer::public(),
            0,
            CardRef::Note("same".to_string()),
            "alice",
            Locale::En,
        )
        .await
        .unwrap();
    }
    assert_eq!(
        get(&state, &target, &Viewer::public()).await.unwrap().0.columns[0]
            .cards
            .len(),
        2
    );
}

#[tokio::test]
async fn duplicates_stored_before_the_rule_still_load_and_move() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let number = issue::create(&state, &target, "bug", "b", "alice")
        .await
        .unwrap()
        .number;
    let column = |name: &str, id: u64| BoardColumn {
        name: name.to_string(),
        cards: vec![BoardCard {
            id,
            card: CardRef::Issue(number),
        }],
        ..BoardColumn::default()
    };
    let stored = Board {
        columns: vec![column("todo", 0), column("done", 1)],
        next_card_id: 2,
    };
    let _ = board::put_board(state.backend.as_ref(), &state.cipher, &target.uid, &stored, None)
        .await
        .unwrap();

    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    assert_eq!(board.columns.iter().map(|c| c.cards.len()).sum::<usize>(), 2);
    move_card_to_column(&state, &target, &Viewer::public(), 0, 1, "alice", Locale::En)
        .await
        .unwrap();
    let _ = remove_card(&state, &target, &Viewer::public(), 1, Locale::En)
        .await
        .unwrap();
    assert_eq!(
        get(&state, &target, &Viewer::public()).await.unwrap().0.columns[1]
            .cards
            .len(),
        1
    );
}
