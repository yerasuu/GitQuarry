use crate::{blank_board, common};

use common::{test_state, test_target};
use gitquarry_tracker::domain::board::*;
use gitquarry_tracker::domain::issue;
use gitquarry_tracker::storage::board::CardRef;
use gitquarry_wire::tracker::Viewer;
use s3db::Cas;

#[tokio::test]
async fn a_new_board_has_four_bound_columns_and_is_not_stored() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    let (board, etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    let columns: Vec<_> = board
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.bound_state.as_deref()))
        .collect();
    assert_eq!(
        columns,
        [
            ("To do", Some("open")),
            ("In progress", Some("open")),
            ("To review", Some("open")),
            ("Done", Some("closed")),
        ]
    );
    assert!(
        board
            .columns
            .iter()
            .all(|c| c.cards.is_empty() && c.wip_limit.is_none())
    );
    assert!(etag.is_none());
}

#[tokio::test]
async fn the_first_change_stores_the_starting_columns() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    assert_eq!(add_column(&state, &target, "shipped").await.unwrap(), Cas::Ok);
    let (board, etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    let names: Vec<_> = board.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["To do", "In progress", "To review", "Done", "shipped"]);
    assert!(etag.is_some());
}

#[tokio::test]
async fn a_board_with_every_column_removed_stays_empty() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    for _ in 0..4 {
        let cas = remove_column(&state, &target, &Viewer::public(), 0, gitquarry_i18n::Locale::En)
            .await
            .unwrap();
        assert_eq!(cas, Cas::Ok);
    }
    let (board, etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    assert!(board.columns.is_empty());
    assert!(etag.is_some());
}

#[tokio::test]
async fn add_column_rejects_an_empty_name() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    assert!(add_column(&state, &target, "   ").await.is_err());
}

#[tokio::test]
async fn add_column_then_get_roundtrips() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let _ = add_column(&state, &target, "todo").await.unwrap();
    let _ = add_column(&state, &target, "done").await.unwrap();
    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    assert_eq!(board.columns.len(), 2);
    assert_eq!(board.columns[0].name, "todo");
    assert_eq!(board.columns[1].name, "done");
}

#[tokio::test]
async fn add_card_rejects_a_dangling_issue_number() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let _ = add_column(&state, &target, "todo").await.unwrap();
    let err = add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::Issue(999),
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("doesn't exist"));
}

#[tokio::test]
async fn add_card_accepts_a_real_issue_and_a_note() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let created_issue = issue::create(&state, &target, "bug", "body", "alice").await.unwrap();
    let _ = add_column(&state, &target, "todo").await.unwrap();

    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::Issue(created_issue.number),
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();
    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::Note("write docs".to_string()),
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();

    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    assert_eq!(board.columns[0].cards.len(), 2);
    assert_eq!(board.columns[0].cards[0].card, CardRef::Issue(created_issue.number));
    assert_eq!(board.columns[0].cards[1].card, CardRef::Note("write docs".to_string()));
    // Ids are minted sequentially and never reused.
    assert_eq!(board.next_card_id, 2);
}

#[tokio::test]
async fn add_card_accepts_a_real_merge_request() {
    let dir = tempfile::tempdir().unwrap();
    let (state, fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    fake.merge_requests.lock().unwrap().insert(7);
    let _ = add_column(&state, &target, "todo").await.unwrap();

    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::MergeRequest(7),
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap();

    let err = add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::MergeRequest(8),
        "alice",
        gitquarry_i18n::Locale::En,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("doesn't exist"));
}

#[tokio::test]
async fn move_card_to_column_relocates_it() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let locale = gitquarry_i18n::Locale::En;
    let _ = add_column(&state, &target, "todo").await.unwrap();
    let _ = add_column(&state, &target, "done").await.unwrap();
    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::Note("task".to_string()),
        "alice",
        locale,
    )
    .await
    .unwrap();

    move_card_to_column(&state, &target, &Viewer::public(), 0, 1, "alice", locale)
        .await
        .unwrap();

    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    assert!(board.columns[0].cards.is_empty());
    assert_eq!(board.columns[1].cards.len(), 1);
    assert_eq!(board.columns[1].cards[0].id, 0);
}

#[tokio::test]
async fn move_card_up_and_down_swap_neighbors_and_are_a_noop_at_the_edge() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let locale = gitquarry_i18n::Locale::En;
    let _ = add_column(&state, &target, "todo").await.unwrap();
    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::Note("first".to_string()),
        "alice",
        locale,
    )
    .await
    .unwrap();
    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::Note("second".to_string()),
        "alice",
        locale,
    )
    .await
    .unwrap();

    // id 0 ("first") is at position 0 already — moving up is a no-op.
    let _ = move_card_up(&state, &target, &Viewer::public(), 0, locale)
        .await
        .unwrap();
    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    assert_eq!(board.columns[0].cards[0].card, CardRef::Note("first".to_string()));

    let _ = move_card_down(&state, &target, &Viewer::public(), 0, locale)
        .await
        .unwrap();
    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    assert_eq!(board.columns[0].cards[0].card, CardRef::Note("second".to_string()));
    assert_eq!(board.columns[0].cards[1].card, CardRef::Note("first".to_string()));
}

#[tokio::test]
async fn remove_card_removes_it() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let locale = gitquarry_i18n::Locale::En;
    let _ = add_column(&state, &target, "todo").await.unwrap();
    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::Note("task".to_string()),
        "alice",
        locale,
    )
    .await
    .unwrap();

    let _ = remove_card(&state, &target, &Viewer::public(), 0, locale)
        .await
        .unwrap();

    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    assert!(board.columns[0].cards.is_empty());
}

#[tokio::test]
async fn remove_column_rejects_a_non_empty_column() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let locale = gitquarry_i18n::Locale::En;
    let _ = add_column(&state, &target, "todo").await.unwrap();
    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::Note("task".to_string()),
        "alice",
        locale,
    )
    .await
    .unwrap();

    assert!(
        remove_column(&state, &target, &Viewer::public(), 0, locale)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn remove_column_deletes_an_empty_column() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let locale = gitquarry_i18n::Locale::En;
    let _ = add_column(&state, &target, "todo").await.unwrap();
    let _ = add_column(&state, &target, "done").await.unwrap();

    let _ = remove_column(&state, &target, &Viewer::public(), 0, locale)
        .await
        .unwrap();

    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    assert_eq!(board.columns.len(), 1);
    assert_eq!(board.columns[0].name, "done");
}

fn is_invalid(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<gitquarry_tracker::domain::DomainError>(),
        Some(gitquarry_tracker::domain::DomainError::Invalid(_))
    )
}

#[tokio::test]
async fn column_names_and_notes_are_capped() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let locale = gitquarry_i18n::Locale::En;

    assert!(is_invalid(
        &add_column(&state, &target, &"c".repeat(65)).await.unwrap_err()
    ));
    assert!(is_invalid(&add_column(&state, &target, "to\ndo").await.unwrap_err()));
    let _ = add_column(&state, &target, &"c".repeat(64)).await.unwrap();
    assert!(is_invalid(
        &rename_column(&state, &target, 0, &"c".repeat(65), locale)
            .await
            .unwrap_err()
    ));

    let long_note = CardRef::Note("n".repeat(2 * 1024 + 1));
    assert!(is_invalid(
        &add_card(&state, &target, &Viewer::public(), 0, long_note, "alice", locale)
            .await
            .unwrap_err()
    ));
    let escape = CardRef::Note("note\u{1b}[2J".to_string());
    assert!(is_invalid(
        &add_card(&state, &target, &Viewer::public(), 0, escape, "alice", locale)
            .await
            .unwrap_err()
    ));
    let fits = CardRef::Note(format!("first line\nsecond{}", "n".repeat(1024)));
    add_card(&state, &target, &Viewer::public(), 0, fits, "alice", locale)
        .await
        .unwrap();
}

/// Long notes used to fill the board's object before its card cap did, and the
/// next one failed as a storage error (#854).
#[tokio::test]
async fn a_board_full_of_long_notes_refuses_one_more_and_still_changes() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let locale = gitquarry_i18n::Locale::En;
    for i in 0..16 {
        let _ = add_column(&state, &target, &format!("{i:-<64}")).await.unwrap();
    }
    let note = || CardRef::Note("n".repeat(2 * 1024));

    let mut added = 0;
    let refused = loop {
        match add_card(&state, &target, &Viewer::public(), added % 16, note(), "alice", locale).await {
            Ok(moved) => assert_eq!(moved.cas, Cas::Ok),
            Err(e) => break e,
        }
        added += 1;
    };

    assert!(is_invalid(&refused), "{refused:#}");
    assert_eq!(added, 120);
    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    let first = board.columns[0].cards[0].id;
    assert_eq!(
        remove_card(&state, &target, &Viewer::public(), first, locale)
            .await
            .unwrap(),
        Cas::Ok
    );
    for _ in added - 1..200 {
        let card = CardRef::Note("n".to_string());
        let moved = add_card(&state, &target, &Viewer::public(), 0, card, "alice", locale)
            .await
            .unwrap();
        assert_eq!(moved.cas, Cas::Ok);
    }
    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    let last = board.columns[0].cards[0].id;
    move_card_to_column(&state, &target, &Viewer::public(), last, 1, "alice", locale)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_board_caps_its_columns_and_cards() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let locale = gitquarry_i18n::Locale::En;
    const MAX_COLUMNS: usize = 16;
    const MAX_CARDS: usize = 200;

    for i in 0..MAX_COLUMNS {
        let _ = add_column(&state, &target, &format!("c{i}")).await.unwrap();
    }
    assert!(is_invalid(&add_column(&state, &target, "one more").await.unwrap_err()));

    for i in 0..MAX_CARDS {
        let card = CardRef::Note(format!("n{i}"));
        add_card(
            &state,
            &target,
            &Viewer::public(),
            i % MAX_COLUMNS,
            card,
            "alice",
            locale,
        )
        .await
        .unwrap();
    }
    let card = CardRef::Note("one more".to_string());
    assert!(is_invalid(
        &add_card(&state, &target, &Viewer::public(), 0, card, "alice", locale)
            .await
            .unwrap_err()
    ));

    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    let first = board.columns[0].cards[0].id;
    let _ = remove_card(&state, &target, &Viewer::public(), first, locale)
        .await
        .unwrap();
    add_card(
        &state,
        &target,
        &Viewer::public(),
        0,
        CardRef::Note("fits again".to_string()),
        "alice",
        locale,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn move_card_to_position_inserts_at_the_index_and_clamps() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _fake) = test_state(dir.path()).await;
    let target = test_target();
    blank_board(&state, &target).await;
    let locale = gitquarry_i18n::Locale::En;
    let _ = add_column(&state, &target, "todo").await.unwrap();
    let _ = add_column(&state, &target, "done").await.unwrap();
    for text in ["a", "b", "c"] {
        add_card(
            &state,
            &target,
            &Viewer::public(),
            0,
            CardRef::Note(text.to_string()),
            "alice",
            locale,
        )
        .await
        .unwrap();
    }
    move_card_to_column(&state, &target, &Viewer::public(), 0, 1, "alice", locale)
        .await
        .unwrap();
    move_card_to_position(
        &state,
        &target,
        &Viewer::public(),
        2,
        CardPlace {
            column: 1,
            position: Some(0),
        },
        "alice",
        locale,
    )
    .await
    .unwrap();
    move_card_to_position(
        &state,
        &target,
        &Viewer::public(),
        1,
        CardPlace {
            column: 1,
            position: Some(99),
        },
        "alice",
        locale,
    )
    .await
    .unwrap();

    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    let ids: Vec<u64> = board.columns[1].cards.iter().map(|c| c.id).collect();
    assert_eq!(ids, [2, 0, 1]);
    assert!(board.columns[0].cards.is_empty());

    move_card_to_position(
        &state,
        &target,
        &Viewer::public(),
        1,
        CardPlace {
            column: 1,
            position: Some(1),
        },
        "alice",
        locale,
    )
    .await
    .unwrap();
    let (board, _etag) = get(&state, &target, &Viewer::public()).await.unwrap();
    let ids: Vec<u64> = board.columns[1].cards.iter().map(|c| c.id).collect();
    assert_eq!(ids, [2, 1, 0]);
}
