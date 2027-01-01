//! The board around confidential issues, for a viewer who may not see them: it
//! reads and changes as one that never had their cards, which stay stored for
//! whoever does see them.

use crate::web_confidential::{Answer, HIDDEN, Repos, call, damage, developer, public_issue, put, repos};

use axum::http::StatusCode;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use gitquarry_tracker::storage::board::{Board, BoardCard, BoardColumn, CardRef, get_board, put_board};
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::Viewer;
use s3db::Cas;
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// Confidential like [`HIDDEN`], with no reader.
const OTHERS: [u64; 4] = [4, 5, 6, 7];
const NO_CARD: u64 = 99;

fn column(name: &str, cards: &[(u64, CardRef)]) -> BoardColumn {
    let cards = cards.iter().cloned().map(|(id, card)| BoardCard { id, card });
    BoardColumn {
        name: name.to_string(),
        cards: cards.collect(),
        ..BoardColumn::default()
    }
}

async fn store_board(state: &TrackerState, target: &TrackerTarget, columns: Vec<BoardColumn>) {
    let (_, etag) = get_board(state.backend.as_ref(), &state.cipher, &target.uid)
        .await
        .unwrap();
    let board = Board {
        columns,
        next_card_id: 1000,
    };
    let stored = put_board(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &board,
        etag.as_deref(),
    )
    .await;
    assert_eq!(stored.unwrap(), Cas::Ok);
}

async fn stored(state: &TrackerState, target: &TrackerTarget) -> Board {
    let board = get_board(state.backend.as_ref(), &state.cipher, &target.uid).await;
    board.unwrap().0
}

fn is_hidden(card: &BoardCard) -> bool {
    matches!(card.card, CardRef::Issue(number) if number == HIDDEN || OTHERS.contains(&number))
}

/// The ids of the hidden cards of each column of the board with them.
async fn hidden_cards(r: &Repos) -> Vec<Vec<u64>> {
    let board = stored(&r.state, &r.with).await;
    let hidden = |column: &BoardColumn| column.cards.iter().filter(|c| is_hidden(c)).map(|c| c.id).collect();
    board.columns.iter().map(hidden).collect()
}

/// The same board in both repos but for the hidden cards of one: first, between
/// others, last and alone in a column. "done" closes what enters it.
async fn boards() -> Repos {
    let r = repos().await;
    for number in OTHERS {
        let issue = IssueMeta {
            confidential: true,
            ..public_issue(number)
        };
        put(&r.state, &r.with, &issue).await;
    }
    let mut columns = vec![
        column(
            "to do",
            &[
                (1, CardRef::Issue(HIDDEN)),
                (2, CardRef::Issue(1)),
                (3, CardRef::Issue(4)),
                (4, CardRef::Issue(3)),
                (5, CardRef::Issue(5)),
            ],
        ),
        column("done", &[(6, CardRef::Note("note".to_string()))]),
        column("empty", &[(7, CardRef::Issue(6)), (8, CardRef::Issue(7))]),
        column("last", &[]),
    ];
    columns[1].bound_state = Some("closed".to_string());
    columns[0].wip_limit = Some(2);
    store_board(&r.state, &r.with, columns.clone()).await;
    for column in &mut columns {
        column.cards.retain(|card| !is_hidden(card));
    }
    store_board(&r.state, &r.without, columns).await;
    r
}

fn cards_of(answer: &Answer) -> Vec<Vec<u64>> {
    let ids = |column: &Value| {
        let cards = column["cards"].as_array().unwrap();
        cards.iter().map(|card| card["id"].as_u64().unwrap()).collect()
    };
    answer.json()["columns"].as_array().unwrap().iter().map(ids).collect()
}

/// Asks both repos the same as `viewer`, whom they must answer alike, and gives
/// the answer.
async fn both(r: &Repos, route: &str, viewer: Option<&Viewer>, body: Option<&Value>) -> Answer {
    let with = call(&r.state, &r.with, route, viewer, body).await;
    let without = call(&r.state, &r.without, route, viewer, body).await;
    assert_eq!(
        with.comparable(),
        without.comparable(),
        "{route} {body:?} for {viewer:?}"
    );
    with
}

fn moved(column: usize, position: Option<usize>) -> Value {
    json!({ "actor": "carol", "to_column_index": column, "to_position": position })
}

#[tokio::test]
async fn whoever_may_not_see_an_issue_reads_a_board_without_its_card() {
    let r = boards().await;
    let other = Viewer::account(Uid::new(), false);
    for viewer in [None, Some(&Viewer::public()), Some(&other)] {
        let board = both(&r, "board", viewer, None).await;
        assert_eq!(cards_of(&board), [vec![2, 4], vec![6], vec![], vec![]]);
    }
    let board = call(&r.state, &r.with, "board", Some(&r.reader), None).await;
    assert_eq!(cards_of(&board), [vec![1, 2, 4], vec![6], vec![], vec![]]);
    let board = call(&r.state, &r.with, "board", Some(&developer()), None).await;
    assert_eq!(cards_of(&board), [vec![1, 2, 3, 4, 5], vec![6], vec![7, 8], vec![]]);
}

#[tokio::test]
async fn a_hidden_card_is_no_card_to_whoever_names_it() {
    let r = boards().await;
    let before = stored(&r.state, &r.with).await;
    let issue = async || {
        let (issue, etag) = get_issue_unfiltered(r.state.backend.as_ref(), &r.state.cipher, &r.with.uid, HIDDEN)
            .await
            .unwrap();
        (issue.unwrap().state_id().to_string(), etag)
    };
    let issue_before = issue().await;
    let other = Viewer::account(Uid::new(), false);
    for viewer in [None, Some(&other)] {
        for (action, body) in [
            ("move", moved(0, Some(0))),
            ("move", moved(1, None)),
            ("move", moved(9, None)),
            ("reorder", json!("Up")),
            ("reorder", json!("Down")),
            ("remove", Value::Null),
        ] {
            let ask = async |card: u64| {
                let route = format!("board/cards/{card}/{action}");
                call(&r.state, &r.with, &route, viewer, Some(&body)).await
            };
            let (hidden, missing) = (ask(1).await, ask(NO_CARD).await);
            assert_eq!(hidden.status, StatusCode::NOT_FOUND, "{action} {body}: {}", hidden.body);
            assert_eq!(hidden.comparable(), missing.comparable(), "{action} {body}");
        }
        // Not that it is on the board already.
        for column in [1, 3, 9] {
            let ask = async |number: u64| {
                let body = json!({ "actor": "carol", "card": { "Issue": number } });
                let route = format!("board/columns/{column}/cards");
                call(&r.state, &r.with, &route, viewer, Some(&body)).await
            };
            let (hidden, missing) = (ask(HIDDEN).await, ask(NO_CARD).await);
            assert_eq!(hidden.status, StatusCode::BAD_REQUEST, "{}", hidden.body);
            assert_eq!(hidden.comparable(), missing.comparable(), "column {column}");
        }
    }
    let after = stored(&r.state, &r.with).await;
    assert_eq!(
        serde_json::to_value(&after).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
    assert_eq!(issue().await, issue_before, "the issue was moved");
}

#[tokio::test]
async fn whoever_may_see_an_issue_still_moves_its_card() {
    let r = boards().await;
    let answer = call(
        &r.state,
        &r.with,
        "board/cards/1/move",
        Some(&r.reader),
        Some(&moved(1, Some(0))),
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(answer.json()["transitioned"]["state"], "closed", "{}", answer.body);
    let board = call(&r.state, &r.with, "board", Some(&developer()), None).await;
    assert_eq!(cards_of(&board)[..2], [vec![2, 3, 4, 5], vec![1, 6]]);
}

/// A place counted over the stored cards, or a neighbor that doesn't show, would
/// leave the board as it was, or in another order than the one asked for.
#[tokio::test]
async fn moves_count_only_the_cards_that_show() {
    let r = boards().await;
    let reorder = |direction: &str| json!(direction);
    for (route, body, expected) in [
        ("board/cards/4/reorder", reorder("Up"), [vec![4, 2], vec![6]]),
        ("board/cards/4/reorder", reorder("Up"), [vec![4, 2], vec![6]]),
        ("board/cards/4/reorder", reorder("Down"), [vec![2, 4], vec![6]]),
        ("board/cards/4/reorder", reorder("Down"), [vec![2, 4], vec![6]]),
        ("board/cards/2/move", moved(0, Some(1)), [vec![4, 2], vec![6]]),
        ("board/cards/2/move", moved(0, Some(0)), [vec![2, 4], vec![6]]),
        ("board/cards/2/move", moved(0, Some(9)), [vec![4, 2], vec![6]]),
        ("board/cards/4/move", moved(1, Some(1)), [vec![2], vec![6, 4]]),
        ("board/cards/6/move", moved(0, Some(1)), [vec![2, 6], vec![4]]),
        ("board/cards/2/remove", Value::Null, [vec![6], vec![4]]),
    ] {
        let answer = both(&r, route, None, Some(&body)).await;
        assert_eq!(answer.status, StatusCode::OK, "{route} {body}: {}", answer.body);
        let board = both(&r, "board", None, None).await;
        assert_eq!(cards_of(&board)[..2], expected, "{route} {body}");
    }
    let hidden: Vec<BTreeSet<u64>> = hidden_cards(&r)
        .await
        .into_iter()
        .map(|ids| ids.into_iter().collect())
        .collect();
    assert_eq!(hidden, [[1, 3, 5].into(), [].into(), [7, 8].into(), BTreeSet::new()]);
}

#[tokio::test]
async fn a_column_with_nothing_but_hidden_cards_goes_and_leaves_them_to_the_nearest() {
    let r = boards().await;
    for column in [0, 1] {
        let refused = both(&r, &format!("board/columns/{column}/remove"), None, Some(&Value::Null)).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    }
    let seen = call(
        &r.state,
        &r.with,
        "board/columns/2/remove",
        Some(&developer()),
        Some(&Value::Null),
    )
    .await;
    assert_eq!(seen.status, StatusCode::BAD_REQUEST, "{}", seen.body);

    let gone = both(&r, "board/columns/2/remove", None, Some(&Value::Null)).await;
    assert_eq!((gone.status, gone.body.as_str()), (StatusCode::OK, "true"));
    both(&r, "board", None, None).await;
    assert_eq!(hidden_cards(&r).await, [vec![1, 3, 5], vec![7, 8], vec![]]);
    // Being left somewhere else is not being moved there.
    let (issue, _) = get_issue_unfiltered(r.state.backend.as_ref(), &r.state.cipher, &r.with.uid, 6)
        .await
        .unwrap();
    assert_eq!(issue.unwrap().state_id(), "open");
}

#[tokio::test]
async fn replacing_the_columns_keeps_the_hidden_cards_too() {
    let r = boards().await;
    let board = both(&r, "board", None, None).await.json();
    let fields = |at: usize| {
        let mut column = board["columns"][at].clone();
        column.as_object_mut().unwrap().remove("cards");
        column
    };
    let expected: Vec<Value> = (0..4).map(fields).collect();
    let new = json!({ "from": null, "fields": { "name": "new", "bound_state": null, "wip_limit": null } });
    let placed = |at: usize| json!({ "from": at, "fields": fields(at) });

    let columns = json!([new, placed(1)]);
    let refused = json!({ "expected": expected, "columns": columns });
    let refused = both(&r, "board/columns/replace", None, Some(&refused)).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);

    let columns = json!([new, placed(3), placed(0), placed(1)]);
    let body = json!({ "expected": expected, "columns": columns });
    let replaced = both(&r, "board/columns/replace", None, Some(&body)).await;
    assert_eq!((replaced.status, replaced.body.as_str()), (StatusCode::OK, "true"));
    let board = both(&r, "board", None, None).await;
    assert_eq!(cards_of(&board), [vec![], vec![], vec![2, 4], vec![6]]);
    assert_eq!(hidden_cards(&r).await, [vec![], vec![7, 8], vec![1, 3, 5], vec![]]);
}

/// There is nowhere to leave its cards, but the issues are still there.
#[tokio::test]
async fn the_last_column_goes_as_if_it_were_empty() {
    let r = boards().await;
    store_board(&r.state, &r.with, vec![column("only", &[(1, CardRef::Issue(HIDDEN))])]).await;
    store_board(&r.state, &r.without, vec![column("only", &[])]).await;
    let gone = both(&r, "board/columns/0/remove", None, Some(&Value::Null)).await;
    assert_eq!((gone.status, gone.body.as_str()), (StatusCode::OK, "true"));
    assert!(stored(&r.state, &r.with).await.columns.is_empty());
    let issue = call(&r.state, &r.with, &format!("issues/{HIDDEN}"), Some(&developer()), None).await;
    assert_eq!(issue.status, StatusCode::OK, "{}", issue.body);
}

#[tokio::test]
async fn hidden_cards_take_no_room_on_a_full_board() {
    let r = boards().await;
    let notes: Vec<_> = (100..299).map(|id| (id, CardRef::Note("n".to_string()))).collect();
    store_board(&r.state, &r.without, vec![column("full", &notes)]).await;
    let mut cards = vec![(1, CardRef::Issue(HIDDEN)), (3, CardRef::Issue(4))];
    cards.extend(notes);
    store_board(&r.state, &r.with, vec![column("full", &cards)]).await;
    let note = json!({ "actor": "carol", "card": { "Note": "one more" } });
    for status in [StatusCode::OK, StatusCode::BAD_REQUEST] {
        let answer = both(&r, "board/columns/0/cards", None, Some(&note)).await;
        assert_eq!(answer.status, status, "{}", answer.body);
    }
}

/// Whether it is confidential can't be told, so it is treated as such.
#[tokio::test]
async fn the_card_of_an_issue_that_cannot_be_parsed_is_hidden_too() {
    let r = boards().await;
    damage(&r.state, &r.with, HIDDEN).await;
    for viewer in [None, Some(&r.reader)] {
        both(&r, "board", viewer, None).await;
        let up = json!("Up");
        let answer = call(&r.state, &r.with, "board/cards/1/reorder", viewer, Some(&up)).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{}", answer.body);
    }
    let board = call(&r.state, &r.with, "board", Some(&developer()), None).await;
    assert_eq!(cards_of(&board)[0], [1, 2, 3, 4, 5]);
}
