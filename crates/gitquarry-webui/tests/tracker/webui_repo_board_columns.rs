#![cfg(feature = "tracker")]
//! Board column actions and duplicate cards, driven through `webui::router`
//! against a real tracker and core.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, blank_board, post_form, tracker_fixture};
use gitquarry_tracker::domain::{board, issue};
use gitquarry_tracker::storage::board::CardRef;
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;

async fn session_as(f: &TrackerFixture, name: &str, perm: Permission) -> (axum::Router, Session) {
    gitquarry_test_support::user(&f.ctx, name, false).await;
    let _ = user::set_repo_perm(&f.ctx, name, "team/proj", Some(perm), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, name).await;
    (app, session)
}

async fn column_names(f: &TrackerFixture) -> Vec<String> {
    let (b, _etag) = board::get(&f.tracker, &f.target, &Viewer::public()).await.unwrap();
    b.columns.into_iter().map(|c| c.name).collect()
}

async fn columns(f: &TrackerFixture, names: &[&str]) {
    blank_board(&f.ctx, &f.target.uid).await;
    for name in names {
        let _ = board::add_column(&f.tracker, &f.target, name).await.unwrap();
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
    board::add_card(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        0,
        CardRef::Issue(number),
        "alice",
        Locale::En,
    )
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
    let (b, _etag) = board::get(&f.tracker, &f.target, &Viewer::public()).await.unwrap();
    assert!(b.columns[1].cards.is_empty());
}

/// Tracker routes have a gate of their own, one per file.
#[tokio::test]
async fn an_admin_cannot_change_the_tracker_of_a_deleted_repo() {
    let f = tracker_fixture(&[]).await;
    columns(&f, &["todo"]).await;
    gitquarry_test_support::user(&f.ctx, "root", true).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let root = Session::login(&app, "root").await;
    gitquarry_core::domain::repo::delete(&f.ctx, &f.repo, "team/proj")
        .await
        .unwrap();

    let repo = ("repo", "team/proj");
    let writes: &[(&str, &[(&str, &str)])] = &[
        ("/_board/add_column", &[repo, ("name", "done")]),
        ("/_issues", &[repo, ("title", "Bug")]),
        ("/_milestones", &[repo, ("title", "v1")]),
    ];
    for (route, fields) in writes {
        let page = root.post(&app, route, fields).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "POST {route}: {}", page.body);
        assert!(
            page.body.contains("is deleted: restore it first"),
            "POST {route}: {}",
            page.body
        );
    }
    assert_eq!(column_names(&f).await, ["todo"]);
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
    let (b, _etag) = board::get(&f.tracker, &f.target, &Viewer::public()).await.unwrap();
    assert_eq!(b.columns[0].cards.len(), 2);
}

#[tokio::test]
async fn a_developer_renames_a_column_and_it_is_audited() {
    let f = tracker_fixture(&[]).await;
    columns(&f, &["todo", "done"]).await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;

    let page = dev.get(&app, "/team/proj?view=board").await;
    assert!(page.body.contains(r#"action="/_board/rename_column""#), "{}", page.body);

    let resp = dev
        .post(
            &app,
            "/_board/rename_column",
            &[("repo", "team/proj"), ("column", "1"), ("name", " shipped ")],
        )
        .await;
    assert!(resp.status.is_redirection(), "{}: {}", resp.status, resp.body);
    assert_eq!(column_names(&f).await, ["todo", "shipped"]);

    let entries = gitquarry_core::storage::audit::list_recent(&f.ctx.backend(), &f.ctx.cipher)
        .await
        .unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.action == "board.rename_column" && e.detail.as_deref() == Some("shipped")),
        "{entries:?}"
    );
}

#[tokio::test]
async fn renaming_to_an_empty_name_or_a_missing_column_is_refused() {
    let f = tracker_fixture(&[]).await;
    columns(&f, &["todo"]).await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;

    let resp = dev
        .post(
            &app,
            "/_board/rename_column",
            &[("repo", "team/proj"), ("column", "0"), ("name", "  ")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{}", resp.body);
    let resp = dev
        .post(
            &app,
            "/_board/rename_column",
            &[("repo", "team/proj"), ("column", "5"), ("name", "x")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND, "{}", resp.body);
    assert_eq!(column_names(&f).await, ["todo"]);
}

#[tokio::test]
async fn a_reporter_cannot_rename_a_column() {
    let f = tracker_fixture(&[]).await;
    columns(&f, &["todo"]).await;
    let (app, reporter) = session_as(&f, "rita", Permission::Reporter).await;

    let resp = reporter
        .post(
            &app,
            "/_board/rename_column",
            &[("repo", "team/proj"), ("column", "0"), ("name", "x")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::FORBIDDEN, "{}", resp.body);
    assert_eq!(column_names(&f).await, ["todo"]);
}

#[tokio::test]
async fn renaming_without_the_csrf_token_is_refused() {
    let f = tracker_fixture(&[]).await;
    columns(&f, &["todo"]).await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;

    let resp = post_form(
        &app,
        "/_board/rename_column",
        Some(&dev.cookie),
        &[("repo", "team/proj"), ("column", "0"), ("name", "x")],
    )
    .await;
    assert!(resp.status.is_client_error(), "{}: {}", resp.status, resp.body);
    assert_ne!(resp.status, StatusCode::NOT_FOUND, "{}", resp.body);
    assert_eq!(column_names(&f).await, ["todo"]);
}

#[tokio::test]
async fn a_developer_reorders_columns_and_the_edges_hold() {
    let f = tracker_fixture(&[]).await;
    columns(&f, &["a", "b", "c"]).await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;

    let page = dev.get(&app, "/team/proj?view=board").await;
    assert!(
        page.body.contains(r#"action="/_board/move_column_up""#),
        "{}",
        page.body
    );
    assert!(
        page.body.contains(r#"action="/_board/move_column_down""#),
        "{}",
        page.body
    );

    let down = |column: &'static str| {
        let (app, dev) = (&app, &dev);
        async move {
            let resp = dev
                .post(
                    app,
                    "/_board/move_column_down",
                    &[("repo", "team/proj"), ("column", column)],
                )
                .await;
            assert!(resp.status.is_redirection(), "{}: {}", resp.status, resp.body);
        }
    };
    down("0").await;
    assert_eq!(column_names(&f).await, ["b", "a", "c"]);
    down("2").await;
    assert_eq!(column_names(&f).await, ["b", "a", "c"]);

    let up = dev
        .post(
            &app,
            "/_board/move_column_up",
            &[("repo", "team/proj"), ("column", "2")],
        )
        .await;
    assert!(up.status.is_redirection(), "{}: {}", up.status, up.body);
    assert_eq!(column_names(&f).await, ["b", "c", "a"]);
    let up = dev
        .post(
            &app,
            "/_board/move_column_up",
            &[("repo", "team/proj"), ("column", "0")],
        )
        .await;
    assert!(up.status.is_redirection(), "{}: {}", up.status, up.body);
    assert_eq!(column_names(&f).await, ["b", "c", "a"]);

    let entries = gitquarry_core::storage::audit::list_recent(&f.ctx.backend(), &f.ctx.cipher)
        .await
        .unwrap();
    assert!(entries.iter().any(|e| e.action == "board.move_column"), "{entries:?}");
}

#[tokio::test]
async fn a_reporter_cannot_reorder_columns_and_a_missing_column_is_a_404() {
    let f = tracker_fixture(&[]).await;
    columns(&f, &["a", "b"]).await;
    let (app, reporter) = session_as(&f, "rita", Permission::Reporter).await;
    let resp = reporter
        .post(
            &app,
            "/_board/move_column_down",
            &[("repo", "team/proj"), ("column", "0")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::FORBIDDEN, "{}", resp.body);

    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    let resp = dev
        .post(
            &app,
            "/_board/move_column_up",
            &[("repo", "team/proj"), ("column", "7")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND, "{}", resp.body);
    assert_eq!(column_names(&f).await, ["a", "b"]);
}

#[tokio::test]
async fn reordering_columns_without_the_csrf_token_is_refused() {
    let f = tracker_fixture(&[]).await;
    columns(&f, &["a", "b"]).await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    let resp = post_form(
        &app,
        "/_board/move_column_down",
        Some(&dev.cookie),
        &[("repo", "team/proj"), ("column", "0")],
    )
    .await;
    assert!(resp.status.is_client_error(), "{}: {}", resp.status, resp.body);
    assert_ne!(resp.status, StatusCode::NOT_FOUND, "{}", resp.body);
    assert_eq!(column_names(&f).await, ["a", "b"]);
}
