#![cfg(feature = "tracker")]
//! The board and the milestones of the web UI around a confidential issue: for
//! whoever may not see it, an administrator without a role in the repo included,
//! they are those of a repo that never had it.

use crate::webui_confidential_issues::{CANARY, Fixture, HIDDEN, comparable, fixture};

use axum::http::StatusCode;
use gitquarry_test_support::Session;
use gitquarry_tracker::domain::milestone;
use gitquarry_tracker::storage::board::{Board, BoardCard, BoardColumn, CardRef, get_board, put_board};
use gitquarry_tracker::storage::issues::{get_issue_unfiltered, put_issue};
use s3db::Cas;

const HIDDEN_CARD: u64 = 5;
const NO_CARD: u64 = 9;

/// Milestone 1 with every issue there is on it, and the board: #1 and #3 in
/// "todo", which holds two at most, and [`HIDDEN`] between them.
async fn planned(hidden: bool) -> Fixture {
    let r = fixture(hidden).await;
    let f = &r.f;
    gitquarry_test_support::user(&f.ctx, "root", true).await;
    let (backend, cipher, uid) = (f.tracker.backend.as_ref(), &f.tracker.cipher, &f.repo.uid);
    milestone::create(&f.tracker, &f.target, "v1", "", "", "")
        .await
        .unwrap();
    for number in [1, HIDDEN, 3] {
        let (issue, etag) = get_issue_unfiltered(backend, cipher, uid, number).await.unwrap();
        let Some(mut issue) = issue else { continue };
        issue.milestone = Some(1);
        let put = put_issue(backend, cipher, uid, &issue, etag.as_deref()).await;
        assert_eq!(put.unwrap(), Cas::Ok);
    }
    let card = |id: u64, number: u64| BoardCard {
        id,
        card: CardRef::Issue(number),
    };
    let mut columns = ["todo", "doing", "done"].map(|name| BoardColumn {
        name: name.to_string(),
        ..BoardColumn::default()
    });
    columns[0].cards = vec![card(3, 1), card(6, 3)];
    columns[0].wip_limit = Some(2);
    columns[2].bound_state = Some("closed".to_string());
    if hidden {
        columns[0].cards.insert(1, card(HIDDEN_CARD, HIDDEN));
    }
    let board = Board {
        columns: columns.into(),
        next_card_id: 10,
    };
    let put = put_board(backend, cipher, uid, &board, None).await;
    assert_eq!(put.unwrap(), Cas::Ok);
    r
}

async fn stored_cards(r: &Fixture) -> Vec<Vec<u64>> {
    let tracker = &r.f.tracker;
    let (board, _) = get_board(tracker.backend.as_ref(), &tracker.cipher, &r.f.repo.uid)
        .await
        .unwrap();
    let ids = |column: &BoardColumn| column.cards.iter().map(|card| card.id).collect();
    board.columns.iter().map(ids).collect()
}

#[tokio::test]
async fn the_board_and_the_milestones_are_those_of_a_repo_without_it() {
    let (with, without) = (planned(true).await, planned(false).await);
    for name in [None, Some("mallory"), Some("bob"), Some("root")] {
        let (mut ours, mut theirs) = (None, None);
        if let Some(name) = name {
            ours = Some(Session::login(&with.app, name).await);
            theirs = Some(Session::login(&without.app, name).await);
        }
        for path in [
            "/team/proj?view=board",
            "/team/proj?view=milestones",
            "/team/proj?view=milestone&number=1",
            "/team/proj?view=milestone&number=1&status=closed",
        ] {
            let cookie = |session: &Option<Session>| session.as_ref().map(|s| s.cookie.clone());
            let shown = Session::get_as(&with.app, path, cookie(&ours).as_deref()).await;
            let plain = Session::get_as(&without.app, path, cookie(&theirs).as_deref()).await;
            assert_eq!(shown.status, StatusCode::OK, "{path} for {name:?}: {}", shown.body);
            assert_eq!(
                comparable(&shown, ours.as_ref(), &with.f.repo.uid),
                comparable(&plain, theirs.as_ref(), &without.f.repo.uid),
                "{path} for {name:?}"
            );
        }
    }
}

#[tokio::test]
async fn whoever_may_see_it_finds_it_on_the_board_and_in_the_totals() {
    let r = planned(true).await;
    for name in ["ana", "carol"] {
        let session = Session::login(&r.app, name).await;
        let board = session.get(&r.app, "/team/proj?view=board").await;
        assert!(
            board.body.contains(&format!("{CANARY} title")),
            "{name}: {}",
            board.body
        );
        assert!(board.body.contains("3 / 2"), "{name}: {}", board.body);
        let page = session.get(&r.app, "/team/proj?view=milestone&number=1").await;
        assert!(page.body.contains(&format!("{CANARY} title")), "{name}: {}", page.body);
        assert!(page.body.contains(r#"max="3""#), "{name}: {}", page.body);
    }
}

/// Every form of the board asks for a role that sees every confidential issue, so
/// none ever gets to say which cards there are to whoever may not.
#[tokio::test]
async fn the_board_forms_are_refused_to_whoever_may_not_see_it() {
    let r = planned(true).await;
    let before = stored_cards(&r).await;
    let card = |id: u64| ("card_id", id.to_string());
    let value = |number: u64| ("value", number.to_string());
    for name in ["mallory", "bob", "root"] {
        let session = Session::login(&r.app, name).await;
        for (route, fields, hidden, missing) in [
            ("move_up", &[][..], card(HIDDEN_CARD), card(NO_CARD)),
            ("move_down", &[][..], card(HIDDEN_CARD), card(NO_CARD)),
            (
                "move_to_column",
                &[("to_column", "2")][..],
                card(HIDDEN_CARD),
                card(NO_CARD),
            ),
            (
                "move_card",
                &[("to_column", "0"), ("position", "0")][..],
                card(HIDDEN_CARD),
                card(NO_CARD),
            ),
            ("remove_card", &[][..], card(HIDDEN_CARD), card(NO_CARD)),
            (
                "add_card",
                &[("column", "1"), ("kind", "issue")][..],
                value(HIDDEN),
                value(9),
            ),
        ] {
            let send = async |(field, id): (&str, String)| {
                let mut all = vec![("repo", "team/proj"), (field, id.as_str())];
                all.extend_from_slice(fields);
                let page = session.post(&r.app, &format!("/_board/{route}"), &all).await;
                (page.status, page.body)
            };
            let (hidden, missing) = (send(hidden).await, send(missing).await);
            assert_eq!(hidden.0, StatusCode::FORBIDDEN, "{route} for {name}: {}", hidden.1);
            assert_eq!(hidden, missing, "{route} for {name}");
        }
    }
    assert_eq!(stored_cards(&r).await, before);
}
