//! Layout rules that only the served stylesheet can break.

use gitquarry_test_support::{Session, ctx};
use std::sync::Arc;

async fn stylesheet() -> String {
    let dir = tempfile::tempdir().unwrap();
    let app = gitquarry_webui::webui::router(Arc::new(ctx(dir.path())));
    Session::get_as(&app, "/_assets/style.css", None).await.body
}

#[tokio::test]
async fn whatever_is_scrolled_to_stays_clear_of_the_sticky_top_bar() {
    assert!(stylesheet().await.contains(":root { scroll-padding-top: 4rem; }"));
}

#[tokio::test]
async fn the_markdown_tools_are_compact_enough_for_one_row_of_a_field() {
    let css = stylesheet().await;
    assert!(css.contains(".composer-toolbar .composer-tool { min-width: 26px;"));
    assert!(css.contains(".composer-toolbar .composer-language { width: 6rem;"));
}

#[tokio::test]
async fn a_title_without_spaces_wraps_instead_of_widening_the_page() {
    let css = stylesheet().await;
    assert!(css.contains("#content :is(h1, h2, h3, h4), .repo-card-title { overflow-wrap: anywhere; }"));
}

#[tokio::test]
async fn the_issue_title_is_not_held_to_the_width_of_an_ordinary_field() {
    // The cap is more specific than any `.issue-new` rule, so it has to leave the title out.
    assert!(
        stylesheet()
            .await
            .contains(r#":not([type="file"]):not(.issue-title-input),"#)
    );
}

#[tokio::test]
async fn the_task_dialog_keeps_its_padding_full_width_fields_and_no_empty_error() {
    let css = stylesheet().await;
    assert!(css.contains("#content .task-form { display: block;"));
    assert!(css.contains("#content .task-dialog .field { max-width: none; }"));
    assert!(css.contains(".task-dialog [data-task-error][hidden] { display: none; }"));
}

#[tokio::test]
async fn the_markdown_view_switches_do_not_look_like_action_buttons() {
    let css = stylesheet().await;
    assert!(css.contains(".composer-bar > .composer-view::before { content: \"\";"));
    assert!(css.contains(".composer-bar > .composer-view[aria-pressed=\"true\"]::before {"));
}
