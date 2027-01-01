#![cfg(feature = "tracker")]
//! The board view, driven through `webui::router` against a real tracker.

use axum::http::StatusCode;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, blank_board, tracker_fixture};
use gitquarry_tracker::storage::board::CardRef;
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;
use std::sync::atomic::Ordering;

async fn board(f: &TrackerFixture) -> String {
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let page = Session::get_as(&app, "/team/proj?view=board", None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

#[tokio::test]
async fn a_new_board_shows_the_starting_columns() {
    let f = tracker_fixture(&[]).await;
    let html = board(&f).await;
    for name in ["To do", "In progress", "To review", "Done"] {
        assert!(html.contains(name), "{name}: {html}");
    }
    assert!(html.contains(r#"data-column-index="3""#), "{html}");
    assert!(!html.contains("no columns yet"), "{html}");
}

#[tokio::test]
async fn board_shows_hint_when_empty() {
    let f = tracker_fixture(&[]).await;
    blank_board(&f.ctx, &f.target.uid).await;
    let html = board(&f).await;
    assert!(html.contains("no columns yet"), "{html}");
    // Anonymous viewer: no manage forms.
    assert!(!html.contains(r#"action="/_board/add_column""#));
}

#[tokio::test]
async fn board_shows_columns_and_cards() {
    let f = tracker_fixture(&[]).await;
    let issue = gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "fix crash", "body", "alice")
        .await
        .unwrap();
    blank_board(&f.ctx, &f.target.uid).await;
    let _ = gitquarry_tracker::domain::board::add_column(&f.tracker, &f.target, "todo")
        .await
        .unwrap();
    gitquarry_tracker::domain::board::add_card(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        0,
        CardRef::Issue(issue.number),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();
    gitquarry_tracker::domain::board::add_card(
        &f.tracker,
        &f.target,
        &Viewer::public(),
        0,
        CardRef::Note("write docs".to_string()),
        "alice",
        Locale::En,
    )
    .await
    .unwrap();

    let html = board(&f).await;
    assert!(html.contains("todo"), "{html}");
    assert!(html.contains("fix crash"), "{html}");
    assert!(html.contains("write docs"), "{html}");
    // Column carries its drop-target index unconditionally (drag-and-drop
    // needs it regardless of viewer permission — only `draggable` on the
    // card itself is manage-gated, see the negative assertion below).
    assert!(html.contains(r#"data-column-index="0""#), "{html}");
    // Anonymous viewer can't manage the board, so cards aren't draggable
    // either — same gate the move-up/down/to-column forms already use.
    assert!(!html.contains("draggable="), "{html}");
}

/// Tracker requests one board render makes with `cards` issue cards on it.
async fn tracker_calls_for_a_board_of(cards: usize) -> usize {
    let f = tracker_fixture(&[]).await;
    blank_board(&f.ctx, &f.target.uid).await;
    let _ = gitquarry_tracker::domain::board::add_column(&f.tracker, &f.target, "todo")
        .await
        .unwrap();
    for i in 0..cards {
        let issue = gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, &format!("task {i}"), "", "alice")
            .await
            .unwrap();
        gitquarry_tracker::domain::board::add_card(
            &f.tracker,
            &f.target,
            &Viewer::public(),
            0,
            CardRef::Issue(issue.number),
            "alice",
            Locale::En,
        )
        .await
        .unwrap();
    }
    let before = f.tracker_calls.load(Ordering::SeqCst);
    let html = board(&f).await;
    for i in 0..cards {
        assert!(html.contains(&format!("task {i}")), "{html}");
    }
    f.tracker_calls.load(Ordering::SeqCst) - before
}

#[tokio::test]
async fn board_reads_its_issue_cards_in_one_call_whatever_their_number() {
    let one = tracker_calls_for_a_board_of(1).await;
    let many = tracker_calls_for_a_board_of(40).await;
    assert_eq!(one, many, "one card: {one} calls, forty cards: {many} calls");
    // The cards' issues, the board, the milestones and the open questions.
    assert!(many <= 4, "{many} tracker calls for one board render");
}

#[tokio::test]
async fn board_shows_a_broken_reference_hint_for_a_dangling_card() {
    // `gitquarry_tracker::domain::board::add_card` always validates its
    // target exists, so a dangling card can't be created through the normal
    // API — this writes the board directly, bypassing that check, the same
    // way a card could end up dangling if whatever it pointed at were later
    // removed without cleaning up cards.
    let f = tracker_fixture(&[]).await;
    let board_state = gitquarry_tracker::storage::board::Board {
        columns: vec![gitquarry_tracker::storage::board::BoardColumn {
            name: "todo".to_string(),
            cards: vec![gitquarry_tracker::storage::board::BoardCard {
                id: 0,
                card: CardRef::Issue(999),
            }],
            ..Default::default()
        }],
        next_card_id: 1,
    };
    let _ = gitquarry_tracker::storage::board::put_board(
        f.tracker.backend.as_ref(),
        &f.tracker.cipher,
        &f.repo.uid,
        &board_state,
        None,
    )
    .await
    .unwrap();

    let html = board(&f).await;
    assert!(html.contains("broken reference"), "{html}");
}

/// `fields` POSTed to `route` by a logged-in user with no grant on
/// `team/proj` after it was made private: refused as 404, the same answer a
/// repo that doesn't exist gets, not as a 403 that confirms it does.
async fn assert_hidden_from_an_outsider(route: &str, fields: &[(&str, &str)]) {
    let f = tracker_fixture(&[]).await;
    let (mut config, etag) = f.repo.remote.get_repo_config().await.unwrap();
    config.visibility = Visibility::Private;
    let _ = gitquarry_core::storage::settings::put_repo_config(
        f.ctx.backend().as_ref(),
        f.repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await
    .unwrap();
    gitquarry_test_support::user(&f.ctx, "mallory", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "mallory").await;

    let mut all = vec![("repo", "team/proj")];
    all.extend_from_slice(fields);
    let page = session.post(&app, route, &all).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{route}: {}", page.body);
    let refusal = gitquarry_i18n::shared::repo::write_permission_required(Locale::En);
    assert!(!page.body.contains(&refusal), "{route}: {}", page.body);
}

#[tokio::test]
async fn board_add_column_404s_for_an_outsider_on_a_private_repo() {
    assert_hidden_from_an_outsider("/_board/add_column", &[("name", "todo")]).await;
}

#[tokio::test]
async fn board_remove_column_404s_for_an_outsider_on_a_private_repo() {
    assert_hidden_from_an_outsider("/_board/remove_column", &[("column", "0")]).await;
}

#[tokio::test]
async fn board_add_card_404s_for_an_outsider_on_a_private_repo() {
    assert_hidden_from_an_outsider("/_board/add_card", &[("column", "0"), ("kind", "note"), ("value", "x")]).await;
}

#[tokio::test]
async fn board_remove_card_404s_for_an_outsider_on_a_private_repo() {
    assert_hidden_from_an_outsider("/_board/remove_card", &[("card_id", "0")]).await;
}

#[tokio::test]
async fn board_move_up_404s_for_an_outsider_on_a_private_repo() {
    assert_hidden_from_an_outsider("/_board/move_up", &[("card_id", "0")]).await;
}

#[tokio::test]
async fn board_move_down_404s_for_an_outsider_on_a_private_repo() {
    assert_hidden_from_an_outsider("/_board/move_down", &[("card_id", "0")]).await;
}

#[tokio::test]
async fn board_move_to_column_404s_for_an_outsider_on_a_private_repo() {
    assert_hidden_from_an_outsider("/_board/move_to_column", &[("card_id", "0"), ("to_column", "0")]).await;
}

#[tokio::test]
async fn board_column_settings_404s_for_an_outsider_on_a_private_repo() {
    assert_hidden_from_an_outsider("/_board/column_settings", &[("column", "0"), ("bound_state", "")]).await;
}

#[tokio::test]
async fn board_rename_column_404s_for_an_outsider_on_a_private_repo() {
    assert_hidden_from_an_outsider("/_board/rename_column", &[("column", "0"), ("name", "x")]).await;
}

#[tokio::test]
async fn board_move_column_404s_for_an_outsider_on_a_private_repo() {
    assert_hidden_from_an_outsider("/_board/move_column_up", &[("column", "0")]).await;
    assert_hidden_from_an_outsider("/_board/move_column_down", &[("column", "0")]).await;
}
