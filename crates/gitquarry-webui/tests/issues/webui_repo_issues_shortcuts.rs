#![cfg(feature = "tracker")]
//! The keyboard shortcuts of the issue pages: the server renders the targets
//! (`data-shortcut`) and the help panel in the viewer's language, and
//! `issue.js` only binds to them.

use axum::http::StatusCode;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::issue;
use std::sync::Arc;

/// One logged-in alice fetching each `(path, locale)` in turn.
async fn pages(f: &TrackerFixture, wanted: &[(&str, &str)]) -> Vec<String> {
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    gitquarry_test_support::user(&f.ctx, "alice", false).await;
    let session = Session::login(&app, "alice").await;
    let mut out = Vec::new();
    for (path, locale) in wanted {
        let cookie = format!("{}; locale={locale}", session.cookie);
        let page = Session::get_as(&app, path, Some(&cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        out.push(page.body);
    }
    out
}

async fn page(f: &TrackerFixture, path: &str, locale: &str) -> String {
    pages(f, &[(path, locale)]).await.remove(0)
}

#[tokio::test]
async fn the_list_carries_the_search_target_and_the_help_panel_in_both_languages() {
    let f = tracker_fixture(&[]).await;
    let both = pages(
        &f,
        &[("/team/proj?view=issues", "es"), ("/team/proj?view=issues", "en")],
    )
    .await;
    let (es, en) = (&both[0], &both[1]);
    assert!(es.contains(">tareas</a>") && es.contains("nueva tarea"), "{es}");
    assert!(en.contains(">tasks</a>") && en.contains("(no tasks yet)"), "{en}");
    assert!(es.contains(r#"id="issue-query" data-shortcut="search""#), "{es}");
    assert!(es.contains(r#"data-shortcut="issues""#), "{es}");
    assert!(es.contains(r#"data-shortcut="new""#), "{es}");
    assert!(
        es.contains(r#"role="dialog""#) && es.contains("atajos de teclado"),
        "{es}"
    );
    assert!(!es.contains("keyboard shortcuts"), "{es}");

    assert!(
        en.contains("keyboard shortcuts") && en.contains("go to the task list"),
        "{en}"
    );
}

#[tokio::test]
async fn the_detail_page_marks_the_edit_target_for_an_editor() {
    let f = tracker_fixture(&[]).await;
    let created = issue::create(&f.tracker, &f.target, "Plan", "b", "alice")
        .await
        .unwrap();
    let html = page(&f, &format!("/team/proj?view=issue&number={}", created.number), "en").await;
    assert!(html.contains(r#"data-shortcut="edit""#), "{html}");
    assert!(html.contains("edit this task"), "{html}");
    assert!(
        html.contains(r#"id="issue-shortcuts""#) && html.contains("hidden"),
        "{html}"
    );
}

#[tokio::test]
async fn the_new_issue_form_carries_the_help_panel_without_a_search_row() {
    let f = tracker_fixture(&[]).await;
    let html = page(&f, "/team/proj?view=new_issue", "en").await;
    assert!(html.contains(r#"data-shortcut="issues""#), "{html}");
    assert!(!html.contains("search the tasks"), "{html}");
}

#[tokio::test]
async fn issue_js_binds_to_the_rendered_help_panel_and_targets() {
    let f = tracker_fixture(&[]).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let script = Session::get_as(&app, "/_assets/issue.js", None).await;
    assert_eq!(script.status, StatusCode::OK);
    assert!(script.body.contains("issue-shortcuts"), "{}", script.body);
    assert!(script.body.contains("data-shortcut"), "{}", script.body);
}

#[tokio::test]
async fn a_shortcut_leaves_the_caret_after_what_the_field_already_holds() {
    let f = tracker_fixture(&[]).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let script = Session::get_as(&app, "/_assets/issue.js", None).await.body;
    assert!(script.contains("node.setSelectionRange(node.value.length, node.value.length)"));
}
