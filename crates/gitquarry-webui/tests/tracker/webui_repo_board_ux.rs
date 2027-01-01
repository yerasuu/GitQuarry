#![cfg(feature = "tracker")]
//! The board's drag-and-drop move route, its filter bar and its WIP state,
//! driven through `webui::router` against a real tracker and core.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, blank_board, tracker_fixture};
use gitquarry_tracker::domain::issue::IssueChange;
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

/// Columns `A` and `B`; `A` holds notes with card ids 0, 1, 2.
async fn board_with_notes(f: &TrackerFixture) {
    blank_board(&f.ctx, &f.target.uid).await;
    let _ = board::add_column(&f.tracker, &f.target, "A").await.unwrap();
    let _ = board::add_column(&f.tracker, &f.target, "B").await.unwrap();
    for text in ["n0", "n1", "n2"] {
        board::add_card(
            &f.tracker,
            &f.target,
            &Viewer::public(),
            0,
            CardRef::Note(text.into()),
            "alice",
            Locale::En,
        )
        .await
        .unwrap();
    }
}

async fn card_ids(f: &TrackerFixture, column: usize) -> Vec<u64> {
    let (b, _etag) = board::get(&f.tracker, &f.target, &Viewer::public()).await.unwrap();
    b.columns[column].cards.iter().map(|c| c.id).collect()
}

#[tokio::test]
async fn move_card_drops_a_card_at_an_exact_position_and_answers_204() {
    let f = tracker_fixture(&[]).await;
    board_with_notes(&f).await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    board::move_card_to_column(&f.tracker, &f.target, &Viewer::public(), 1, 1, "alice", Locale::En)
        .await
        .unwrap();

    let resp = dev
        .post(
            &app,
            "/_board/move_card",
            &[
                ("repo", "team/proj"),
                ("card_id", "2"),
                ("to_column", "1"),
                ("position", "0"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::NO_CONTENT, "{}", resp.body);
    assert_eq!(card_ids(&f, 0).await, [0]);
    assert_eq!(card_ids(&f, 1).await, [2, 1]);

    let resp = dev
        .post(
            &app,
            "/_board/move_card",
            &[
                ("repo", "team/proj"),
                ("card_id", "0"),
                ("to_column", "0"),
                ("position", "9"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::NO_CONTENT, "{}", resp.body);
    assert_eq!(card_ids(&f, 0).await, [0]);
}

#[tokio::test]
async fn move_card_reorders_inside_one_column() {
    let f = tracker_fixture(&[]).await;
    board_with_notes(&f).await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;

    let resp = dev
        .post(
            &app,
            "/_board/move_card",
            &[
                ("repo", "team/proj"),
                ("card_id", "2"),
                ("to_column", "0"),
                ("position", "0"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::NO_CONTENT, "{}", resp.body);
    assert_eq!(card_ids(&f, 0).await, [2, 0, 1]);
}

#[tokio::test]
async fn move_card_refuses_a_reporter_and_a_bad_position() {
    let f = tracker_fixture(&[]).await;
    board_with_notes(&f).await;
    let (app, reporter) = session_as(&f, "rep", Permission::Reporter).await;
    let resp = reporter
        .post(
            &app,
            "/_board/move_card",
            &[
                ("repo", "team/proj"),
                ("card_id", "0"),
                ("to_column", "1"),
                ("position", "0"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::FORBIDDEN, "{}", resp.body);

    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    let resp = dev
        .post(
            &app,
            "/_board/move_card",
            &[
                ("repo", "team/proj"),
                ("card_id", "0"),
                ("to_column", "1"),
                ("position", "x"),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{}", resp.body);
    assert_eq!(card_ids(&f, 0).await, [0, 1, 2]);
}

#[tokio::test]
async fn the_board_page_carries_the_drag_hooks_for_a_developer_only() {
    let f = tracker_fixture(&[]).await;
    board_with_notes(&f).await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    let (_app, rep) = session_as(&f, "rep", Permission::Reporter).await;

    let html = dev.get(&app, "/team/proj?view=board").await.body;
    assert!(html.contains(r#"data-move-url="/_board/move_card""#), "{html}");
    assert!(html.contains(r#"data-card-id="2""#));
    assert!(html.contains("/_assets/board.js"));
    assert!(html.contains("/_board/move_up"), "the form fallback stays");

    let html = rep.get(&app, "/team/proj?view=board").await.body;
    assert!(!html.contains("data-move-url"));
    assert!(!html.contains("/_assets/board.js"));
}

#[tokio::test]
async fn the_filter_keeps_only_matching_issue_cards() {
    let f = tracker_fixture(&[]).await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    blank_board(&f.ctx, &f.target.uid).await;
    let _ = board::add_column(&f.tracker, &f.target, "A").await.unwrap();
    for title in ["mine", "theirs"] {
        let n = issue::create(&f.tracker, &f.target, title, "", "alice")
            .await
            .unwrap()
            .number;
        board::add_card(
            &f.tracker,
            &f.target,
            &Viewer::public(),
            0,
            CardRef::Issue(n),
            "alice",
            Locale::En,
        )
        .await
        .unwrap();
    }
    board::add_card(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        0,
        CardRef::Note("lone memo".into()),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    let _ = issue::change(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        1,
        "alice",
        IssueChange::SetAssignee(Some("dev")),
        Locale::En,
    )
    .await
    .unwrap();

    let all = dev.get(&app, "/team/proj?view=board").await.body;
    assert!(all.contains("mine") && all.contains("theirs") && all.contains("lone memo"));

    let filtered = dev.get(&app, "/team/proj?view=board&assignee=dev").await.body;
    assert!(filtered.contains("mine"), "{filtered}");
    assert!(!filtered.contains("theirs") && !filtered.contains("lone memo"));
    assert!(!filtered.contains("data-move-url"), "dragging is off while filtered");
    assert!(
        filtered.contains(r#"data-card-total="3""#),
        "the WIP count keeps counting every card"
    );
}

#[tokio::test]
async fn a_column_over_its_wip_limit_is_marked() {
    let f = tracker_fixture(&[]).await;
    board_with_notes(&f).await;
    let _ = board::set_column_settings(&f.tracker, &f.target, 0, None, Some(2), Locale::En)
        .await
        .unwrap();
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;
    let html = dev.get(&app, "/team/proj?view=board").await.body;
    assert!(html.contains(r#"class="board-column wip-over""#), "{html}");
    assert!(html.contains("3 / 2"));
}

/// The script rewrites the counter after a drop; a selector that matches
/// nothing leaves the old numbers on the page without an error.
#[tokio::test]
async fn the_drag_script_finds_the_column_counter_the_page_renders() {
    let f = tracker_fixture(&[]).await;
    board_with_notes(&f).await;
    let (app, dev) = session_as(&f, "dev", Permission::Developer).await;

    let script = dev.get(&app, "/_assets/board.js").await.body;
    assert!(
        script.contains(r#"querySelector(".board-column-name .badge")"#),
        "{script}"
    );
    let html = dev.get(&app, "/team/proj?view=board").await.body;
    assert!(
        html.contains(r#"<h3 class="board-column-name">A <span class="badge">3</span>"#),
        "{html}"
    );
}
