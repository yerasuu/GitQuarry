#![cfg(feature = "tracker")]
//! Board column actions and duplicate cards, driven through `webui::router`
//! against a real tracker and core.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::{board, issue};
use gitquarry_tracker::storage::board::CardRef;
use std::sync::Arc;

async fn session_as(f: &TrackerFixture, name: &str, perm: Permission) -> (axum::Router, Session) {
    gitquarry_test_support::user(&f.ctx, name, false).await;
    user::set_repo_perm(&f.ctx, name, "team/proj", Some(perm), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, name).await;
    (app, session)
}

async fn columns(f: &TrackerFixture, names: &[&str]) {
    for name in names {
        board::add_column(&f.tracker, &f.target, name).await.unwrap();
    }
}

#[tokio::test]
async fn adding_a_card_already_on_the_board_is_refused_with_a_message() {
    let f = tracker_fixture(&[]).await;
    columns(&f, &["todo", "done"]).await;
    let number = issue::create(&f.tracker, &f.target, "Bug", "b", "alice")
        .await
        .unwrap()
        .number;
    board::add_card(&f.tracker, &f.target, 0, CardRef::Issue(number), Locale::En)
        .await
        .unwrap();
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;

    let value = number.to_string();
    let resp = dev
        .post(
            &app,
            "/_board/add_card",
            &[
                ("repo", "team/proj"),
                ("column", "1"),
                ("kind", "issue"),
                ("value", &value),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{}", resp.body);
    assert!(resp.body.contains("already on the board"), "{}", resp.body);
    let (b, _etag) = board::get(&f.tracker, &f.target).await.unwrap();
    assert!(b.columns[1].cards.is_empty());
}

#[tokio::test]
async fn the_same_note_text_can_be_added_twice() {
    let f = tracker_fixture(&[]).await;
    columns(&f, &["todo"]).await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    for _ in 0..2 {
        let resp = dev
            .post(
                &app,
                "/_board/add_card",
                &[
                    ("repo", "team/proj"),
                    ("column", "0"),
                    ("kind", "note"),
                    ("value", "same"),
                ],
            )
            .await;
        assert!(resp.status.is_redirection(), "{}: {}", resp.status, resp.body);
    }
    let (b, _etag) = board::get(&f.tracker, &f.target).await.unwrap();
    assert_eq!(b.columns[0].cards.len(), 2);
}
