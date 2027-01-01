//! `/_api/v1/repos/{uid}/board…` and `…/milestones…` around a confidential
//! issue: a token without `confidential_issues` is answered as if its card and
//! its place in the milestone's totals had never been, on a dry run and on the
//! real call alike.

use crate::api_tracker_confidential::{Fixture, HIDDEN, MISSING, fixture, json};

use axum::http::{Method, StatusCode};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_test_support::Page;
use gitquarry_tracker::storage::board::{Board, BoardCard, BoardColumn, CardRef, get_board, put_board};
use s3db::Cas;
use serde_json::{Value, json};

const HIDDEN_CARD: u64 = 5;
const NO_CARD: u64 = 9;
const PLAIN: &[(Subject, Level)] = &[
    (Subject::Issues, Level::Write),
    (Subject::TrackerSettings, Level::Write),
];
const FULL: &[(Subject, Level)] = &[
    (Subject::Issues, Level::Write),
    (Subject::ConfidentialIssues, Level::Write),
    (Subject::TrackerSettings, Level::Write),
];

/// #1 and #3 in "to do" with the hidden one between them and another hidden one
/// alone in "doing"; "done" closes.
async fn with_board(fx: &Fixture) {
    let page = fx
        .call_as(&fx.bearer, Method::POST, "/issues", Some(&json!({ "title": "four" })))
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    fx.store(4, |issue| issue.confidential = true).await;
    let column = |name: &str, bound: Option<&str>, cards: &[(u64, u64)]| BoardColumn {
        name: name.to_string(),
        bound_state: bound.map(str::to_string),
        cards: cards
            .iter()
            .map(|(id, number)| BoardCard {
                id: *id,
                card: CardRef::Issue(*number),
            })
            .collect(),
        wip_limit: None,
    };
    let board = Board {
        columns: vec![
            column("to do", None, &[(3, 1), (HIDDEN_CARD, HIDDEN), (6, 3)]),
            column("doing", None, &[(7, 4)]),
            column("done", Some("closed"), &[]),
        ],
        next_card_id: 10,
    };
    let backend = fx.ctx.backend();
    let put = put_board(backend.as_ref(), &fx.ctx.cipher, &fx.repo, &board, None).await;
    assert_eq!(put.unwrap(), Cas::Ok);
}

async fn stored_cards(fx: &Fixture) -> Vec<Vec<u64>> {
    let (board, _) = get_board(fx.ctx.backend().as_ref(), &fx.ctx.cipher, &fx.repo)
        .await
        .unwrap();
    let ids = |column: &BoardColumn| column.cards.iter().map(|card| card.id).collect();
    board.columns.iter().map(ids).collect()
}

fn cards(page: &Page) -> Vec<Vec<u64>> {
    assert!(page.status.is_success(), "{}", page.body);
    let ids = |column: &Value| {
        let cards = column["cards"].as_array().unwrap();
        cards.iter().map(|card| card["id"].as_u64().unwrap()).collect()
    };
    json(page)["columns"].as_array().unwrap().iter().map(ids).collect()
}

#[tokio::test]
async fn its_card_shows_only_to_a_token_that_is_shown_the_issue() {
    let fx = fixture().await;
    with_board(&fx).await;
    for (owner, levels, expected) in [
        ("alice", FULL, vec![vec![3, HIDDEN_CARD, 6], vec![7], vec![]]),
        ("alice", PLAIN, vec![vec![3, 6], vec![], vec![]]),
        // A reader of the one, not of the other.
        ("bob", FULL, vec![vec![3, HIDDEN_CARD, 6], vec![], vec![]]),
        ("bob", PLAIN, vec![vec![3, 6], vec![], vec![]]),
        ("carol", FULL, vec![vec![3, 6], vec![], vec![]]),
    ] {
        let (_, bearer) = fx.token(owner, Permission::Owner, levels).await;
        let page = fx.call_as(&bearer, Method::GET, "/board", None).await;
        assert_eq!(cards(&page), expected, "{owner} {levels:?}");
    }
}

#[tokio::test]
async fn its_card_is_not_found_and_neither_moves_nor_closes_it() {
    let fx = fixture().await;
    with_board(&fx).await;
    let before = stored_cards(&fx).await;
    for (method, action, body) in [
        (Method::POST, "/move", json!({ "column": 2 })),
        (Method::POST, "/move", json!({ "column": 0, "position": 0 })),
        (Method::POST, "/move", json!({ "column": 8 })),
        (Method::DELETE, "", json!({})),
    ] {
        for dry_run in ["?dry_run=true", ""] {
            let ask = async |card: u64| {
                let path = format!("/board/cards/{card}{action}{dry_run}");
                fx.call_as(&fx.bearer, method.clone(), &path, Some(&body)).await
            };
            let (hidden, missing) = (ask(HIDDEN_CARD).await, ask(NO_CARD).await);
            assert_eq!(
                hidden.status,
                StatusCode::NOT_FOUND,
                "{action}{dry_run} {body}: {}",
                hidden.body
            );
            assert_eq!((hidden.status, hidden.body), (missing.status, missing.body));
        }
    }
    let card = r#"{"type":"issue","number":N}"#;
    for column in [0, 2] {
        let path = format!("/board/columns/{column}/cards");
        let page = fx.hidden_as_missing(Method::POST, &path, Some(card)).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
        let path = format!("{path}?dry_run=true");
        let preview = async |number: u64| {
            let body = json!({ "type": "issue", "number": number });
            let page = fx.call_as(&fx.bearer, Method::POST, &path, Some(&body)).await;
            (page.status, page.body)
        };
        let (status, body) = preview(HIDDEN).await;
        let as_missing = body.replace(&format!("\"number\":{HIDDEN}"), &format!("\"number\":{MISSING}"));
        assert_eq!((status, as_missing), preview(MISSING).await);
    }
    assert_eq!(stored_cards(&fx).await, before);
    let (_, full) = fx.token("alice", Permission::Owner, FULL).await;
    let page = fx.call_as(&full, Method::GET, &format!("/issues/{HIDDEN}"), None).await;
    assert_eq!(json(&page)["state"], "open", "{}", page.body);
}

#[tokio::test]
async fn a_move_and_its_dry_run_count_the_same_cards() {
    let fx = fixture().await;
    with_board(&fx).await;
    for (card, body, expected) in [
        (3, json!({ "column": 0, "position": 1 }), [vec![6, 3], vec![], vec![]]),
        (3, json!({ "column": 0, "position": 0 }), [vec![3, 6], vec![], vec![]]),
        (6, json!({ "column": 1, "position": 0 }), [vec![3], vec![6], vec![]]),
    ] {
        for dry_run in ["?dry_run=true", ""] {
            let path = format!("/board/cards/{card}/move{dry_run}");
            let page = fx.call_as(&fx.bearer, Method::POST, &path, Some(&body)).await;
            assert_eq!(cards(&page), expected, "{path} {body}");
        }
    }
    let mut stored = stored_cards(&fx).await;
    stored.iter_mut().for_each(|ids| ids.sort_unstable());
    assert_eq!(stored, [vec![3, HIDDEN_CARD], vec![6, 7], vec![]]);
}

#[tokio::test]
async fn a_column_that_reads_empty_is_removed_as_its_dry_run_says() {
    let fx = fixture().await;
    with_board(&fx).await;
    let (_, plain) = fx.token("alice", Permission::Owner, PLAIN).await;
    let (_, full) = fx.token("alice", Permission::Owner, FULL).await;
    for (bearer, column, status) in [
        (&full, 1, StatusCode::BAD_REQUEST),
        (&plain, 0, StatusCode::BAD_REQUEST),
        (&plain, 1, StatusCode::OK),
    ] {
        let mut answers = Vec::new();
        for dry_run in ["?dry_run=true", ""] {
            let path = format!("/board/columns/{column}{dry_run}");
            let page = fx.call_as(bearer, Method::DELETE, &path, Some(&json!({}))).await;
            assert_eq!(page.status, status, "{path}: {}", page.body);
            answers.push(page.body);
        }
        assert_eq!(answers[0], answers[1], "column {column}");
    }
    assert_eq!(stored_cards(&fx).await, [vec![3, HIDDEN_CARD, 6, 7], vec![]]);
}

#[tokio::test]
async fn a_milestone_counts_it_only_for_a_token_that_is_shown_it() {
    let fx = fixture().await;
    let opened = fx
        .call_as(&fx.bearer, Method::POST, "/milestones", Some(&json!({ "title": "v1" })))
        .await;
    assert_eq!(opened.status, StatusCode::CREATED, "{}", opened.body);
    let (_, full) = fx.token("alice", Permission::Owner, FULL).await;
    for number in [1, HIDDEN, 3] {
        let path = format!("/issues/{number}");
        let page = fx
            .call_as(&full, Method::PATCH, &path, Some(&json!({ "milestone": 1 })))
            .await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    }
    let close = |number: u64| format!("/issues/{number}/close");
    for number in [HIDDEN, 3] {
        let page = fx.call_as(&full, Method::POST, &close(number), Some(&json!({}))).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    }
    let totals = |milestone: &Value| {
        let count = |field: &str| milestone[field].as_u64().unwrap();
        (count("open_issues"), count("closed_issues"))
    };
    let (_, reader) = fx.token("bob", Permission::Owner, FULL).await;
    let (_, stranger) = fx.token("carol", Permission::Owner, FULL).await;
    for (bearer, expected) in [
        (&full, (1, 2)),
        (&reader, (1, 2)),
        (&stranger, (1, 1)),
        (&fx.bearer, (1, 1)),
    ] {
        let page = fx.call_as(bearer, Method::GET, "/milestones", None).await;
        assert_eq!(totals(&json(&page)["items"][0]), expected, "{}", page.body);
        let page = fx.call_as(bearer, Method::GET, "/milestones/1", None).await;
        assert_eq!(totals(&json(&page)), expected, "{}", page.body);
    }
    for (bearer, expected) in [(&full, (1, 2)), (&fx.bearer, (1, 1))] {
        for (method, path) in [
            (Method::PATCH, "/milestones/1?dry_run=true"),
            (Method::PATCH, "/milestones/1"),
            (Method::POST, "/milestones/1/close?dry_run=true"),
            (Method::POST, "/milestones/1/close"),
            (Method::POST, "/milestones/1/reopen"),
        ] {
            let body = if method == Method::PATCH {
                json!({ "description": "x" })
            } else {
                json!({})
            };
            let page = fx.call_as(bearer, method, path, Some(&body)).await;
            assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
            assert_eq!(totals(&json(&page)), expected, "{path}: {}", page.body);
        }
    }
}
