#![cfg(feature = "tracker")]
//! What `issue.js` needs from the server: the hooks for saving without a
//! reload, for the shortcuts and for autocomplete, offered only to who may use
//! them, and forms that stay whole without it.

use axum::http::StatusCode;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use gitquarry_tracker::domain::issue;
use std::sync::Arc;

async fn session_for(f: &TrackerFixture, name: &str, perm: Option<Permission>) -> (axum::Router, Session) {
    gitquarry_test_support::user(&f.ctx, name, false).await;
    if perm.is_some() {
        let _ = user::set_repo_perm(&f.ctx, name, "team/proj", perm, Locale::En)
            .await
            .unwrap();
    }
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, name).await;
    (app, session)
}

async fn new_issue(f: &TrackerFixture, title: &str) -> u64 {
    issue::create(&f.tracker, &f.target, title, "body", "alice")
        .await
        .unwrap()
        .number
}

fn detail(number: u64) -> String {
    format!("/team/proj?view=issue&number={number}")
}

/// The `<form ...>` start tag of each form posting to `action`.
fn form_tags<'a>(html: &'a str, action: &str) -> Vec<&'a str> {
    let needle = format!(r#"action="{action}""#);
    html.split("<form")
        .skip(1)
        .filter_map(|rest| rest.split('>').next())
        .filter(|tag| tag.contains(&needle))
        .collect()
}

#[tokio::test]
async fn a_manager_gets_the_live_forms_the_suggest_fields_and_the_script() {
    let f = tracker_fixture(&[]).await;
    let (app, carol) = session_for(&f, "carol", Some(Permission::Developer)).await;
    let number = new_issue(&f, "Plan").await;
    let html = carol.get(&app, &detail(number)).await.body;

    let fields = form_tags(&html, "/_issues/field");
    assert!(!fields.is_empty(), "{html}");
    for tag in fields.iter().chain(&form_tags(&html, "/_issues/close")) {
        assert!(
            tag.contains("data-live-save") && tag.contains(r#"method="post""#),
            "{tag}"
        );
    }
    assert!(html.contains(&format!(r#"data-issue="{number}""#)), "{html}");
    assert!(html.contains(r#"data-shortcut="assignees""#), "{html}");
    assert!(html.contains(r#"data-shortcut="labels""#), "{html}");
    assert!(html.contains(r#"data-shortcut="comment""#), "{html}");
    assert!(html.contains(r#"data-suggest-users="/_users/suggest""#), "{html}");
    assert!(html.contains(r#"data-suggest-issues="/_issues/suggest""#), "{html}");
    assert!(html.contains("/_assets/issue.js?v="), "{html}");
    assert!(html.contains("change assignees"), "{html}");
}

#[tokio::test]
async fn a_reader_gets_no_live_form_picker_shortcut_or_suggest_field() {
    let f = tracker_fixture(&[]).await;
    let (app, dave) = session_for(&f, "dave", None).await;
    let number = new_issue(&f, "Plan").await;
    let html = dave.get(&app, &detail(number)).await.body;

    for absent in [
        "data-live-save",
        "data-suggest-users",
        "data-suggest-issues",
        r#"data-shortcut="assignees""#,
        r#"data-shortcut="labels""#,
        "change assignees",
    ] {
        assert!(!html.contains(absent), "{absent}: {html}");
    }
    assert!(html.contains(r#"data-shortcut="comment""#), "{html}");
}

#[tokio::test]
async fn the_edit_mode_and_the_new_form_offer_ctrl_enter_and_no_pickers() {
    let f = tracker_fixture(&[]).await;
    let (app, carol) = session_for(&f, "carol", Some(Permission::Developer)).await;
    let number = new_issue(&f, "Plan").await;

    let editing = carol.get(&app, &format!("{}&edit=1", detail(number))).await.body;
    assert!(editing.contains("save or create"), "{editing}");
    assert!(!editing.contains("data-live-save"), "{editing}");
    assert!(!editing.contains("change assignees"), "{editing}");

    let new = carol.get(&app, "/team/proj?view=new_issue").await.body;
    assert!(new.contains("save or create"), "{new}");
    assert!(new.contains(r#"data-suggest-users="/_users/suggest""#), "{new}");
    assert!(new.contains(r#"data-suggest-issues="/_issues/suggest""#), "{new}");
}

/// The script shows the page a save redirects to, or the message that page
/// carries when the save was refused.
#[tokio::test]
async fn a_save_redirects_to_the_page_that_replaces_the_one_on_screen() {
    let f = tracker_fixture(&[]).await;
    let (app, carol) = session_for(&f, "carol", Some(Permission::Developer)).await;
    let number = new_issue(&f, "Plan").await;
    let n = number.to_string();

    let saved = carol
        .post(
            &app,
            "/_issues/field",
            &[
                ("repo", "team/proj"),
                ("number", &n),
                ("field", "estimate"),
                ("estimate", "5"),
            ],
        )
        .await;
    assert!(saved.status.is_redirection(), "{}: {}", saved.status, saved.body);
    let location = saved.headers.get("location").unwrap().to_str().unwrap().to_string();
    let page = carol.get(&app, &location).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        page.body
            .contains(&format!(r#"data-issue="{number}" data-repo="team/proj""#)),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn an_issue_title_reaches_the_page_escaped() {
    let f = tracker_fixture(&[]).await;
    let (app, carol) = session_for(&f, "carol", Some(Permission::Developer)).await;
    let number = new_issue(&f, r#""><img src=x onerror=alert(1)>"#).await;
    let html = carol.get(&app, &detail(number)).await.body;
    assert!(!html.contains("<img src=x"), "{html}");
}

/// The suggestions are data for a text field: the script must have no way of
/// turning one into markup, nor of running text as code.
#[tokio::test]
async fn the_script_is_served_and_writes_no_markup() {
    let f = tracker_fixture(&[]).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let script = Session::get_as(&app, "/_assets/issue.js", None).await;
    assert_eq!(script.status, StatusCode::OK);
    for absent in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "eval(",
    ] {
        assert!(!script.body.contains(absent), "{absent}");
    }
}
