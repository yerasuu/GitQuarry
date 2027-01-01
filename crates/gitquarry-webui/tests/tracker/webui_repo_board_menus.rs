#![cfg(feature = "tracker")]
//! Who gets the board's column and card menus, and what they hold.

use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, blank_board, tracker_fixture};
use gitquarry_tracker::domain::board;
use gitquarry_tracker::storage::board::CardRef;
use gitquarry_wire::tracker::Viewer;
use std::sync::Arc;

/// Column `A` holds one note, column `B` is empty.
async fn two_columns(f: &TrackerFixture) {
    blank_board(&f.ctx, &f.target.uid).await;
    let _ = board::add_column(&f.tracker, &f.target, "A").await.unwrap();
    let _ = board::add_column(&f.tracker, &f.target, "B").await.unwrap();
    let note = CardRef::Note("remember".into());
    board::add_card(&f.tracker, &f.target, &Viewer::public(), 0, note, "alice", Locale::En)
        .await
        .unwrap();
}

async fn page_as(f: &TrackerFixture, name: &str, perm: Permission) -> String {
    gitquarry_test_support::user(&f.ctx, name, false).await;
    let _ = user::set_repo_perm(&f.ctx, name, "team/proj", Some(perm), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, name).await;
    session.get(&app, "/team/proj?view=board").await.body
}

/// Nothing a viewer without write access could act on.
fn assert_read_only(html: &str) {
    assert!(html.contains("remember"), "{html}");
    for absent in [
        "board-menu",
        "board-add",
        "board-newcol",
        r#"action="/_board/"#,
        "draggable=",
    ] {
        assert!(!html.contains(absent), "{absent}: {html}");
    }
}

#[tokio::test]
async fn an_anonymous_viewer_and_a_reporter_get_no_actions() {
    let f = tracker_fixture(&[]).await;
    two_columns(&f).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    assert_read_only(&Session::get_as(&app, "/team/proj?view=board", None).await.body);
    assert_read_only(&page_as(&f, "rita", Permission::Reporter).await);
}

#[tokio::test]
async fn a_developer_gets_a_named_menu_per_column_and_card() {
    let f = tracker_fixture(&[]).await;
    two_columns(&f).await;
    let html = page_as(&f, "dev", Permission::Developer).await;
    for name in ["actions of column A", "actions of column B", "actions of card remember"] {
        assert!(
            html.contains(&format!(r#"<summary aria-label="{name}">"#)),
            "{name}: {html}"
        );
    }
    for action in [
        "move_up",
        "move_down",
        "move_to_column",
        "remove_card",
        "rename_column",
        "column_settings",
        "move_column_up",
        "move_column_down",
        "add_card",
        "add_column",
    ] {
        assert!(
            html.contains(&format!(r#"action="/_board/{action}""#)),
            "{action}: {html}"
        );
    }
}

#[tokio::test]
async fn only_an_empty_column_offers_to_be_deleted_behind_a_confirmation() {
    let f = tracker_fixture(&[]).await;
    two_columns(&f).await;
    let html = page_as(&f, "dev", Permission::Developer).await;
    assert_eq!(html.matches(r#"action="/_board/remove_column""#).count(), 1, "{html}");
    let (before, _) = html.split_once(r#"action="/_board/remove_column""#).unwrap();
    assert!(
        before.ends_with(r#"<summary>delete column</summary><form method="post" "#),
        "{before}"
    );
    assert!(html.contains("confirm delete"), "{html}");
}

#[tokio::test]
async fn every_form_on_the_board_that_posts_carries_the_csrf_token() {
    let f = tracker_fixture(&[]).await;
    two_columns(&f).await;
    let html = page_as(&f, "dev", Permission::Developer).await;
    let forms: Vec<&str> = html
        .split("<form ")
        .skip(1)
        .filter_map(|rest| rest.split_once("</form>").map(|(form, _)| form))
        .filter(|form| form.contains(r#"action="/_board/"#))
        .collect();
    assert!(forms.len() >= 10, "{}", forms.len());
    for form in forms {
        assert!(form.contains(r#"name="csrf""#), "{form}");
    }
}

/// The panel opens in the flow, so where it sits in the column is where the
/// reader has to look for it: by its button, not below every card.
#[tokio::test]
async fn a_column_menu_opens_above_the_cards() {
    let f = tracker_fixture(&[]).await;
    two_columns(&f).await;
    let html = page_as(&f, "dev", Permission::Developer).await;
    let menu = html.find(r#"<summary aria-label="actions of column A">"#).unwrap();
    let cards = html.find(r#"<div class="board-cards">"#).unwrap();
    assert!(menu < cards, "{html}");
}

/// `board.js` marks a column over its limit without a reload, so the page has to
/// hand it the wording the server would have used.
#[tokio::test]
async fn a_limited_column_carries_the_over_limit_title_for_the_drag_script() {
    let f = tracker_fixture(&[]).await;
    two_columns(&f).await;
    let _ = board::set_column_settings(&f.tracker, &f.target, 1, None, Some(1), Locale::En)
        .await
        .unwrap();
    let html = page_as(&f, "dev", Permission::Developer).await;
    assert_eq!(
        html.matches(r#"data-wip-over-title="this column is over its WIP limit""#)
            .count(),
        1,
        "{html}"
    );
}

#[tokio::test]
async fn the_move_menu_names_the_destination_columns() {
    let f = tracker_fixture(&[]).await;
    two_columns(&f).await;
    let html = page_as(&f, "dev", Permission::Developer).await;
    assert!(html.contains(r#"<option value="1">B</option>"#), "{html}");
}
