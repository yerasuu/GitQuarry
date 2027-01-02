#![cfg(feature = "tracker")]
//! `POST /_markdown/preview` and the `composer.js` hooks on the issue forms.

use axum::http::StatusCode;
use gitquarry_test_support::{Session, post_form, tracker_fixture};
use std::sync::Arc;

async fn logged_in() -> (gitquarry_test_support::TrackerFixture, axum::Router, Session) {
    let f = tracker_fixture(&[]).await;
    gitquarry_test_support::user(&f.ctx, "alice", false).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "alice").await;
    (f, app, session)
}

#[tokio::test]
async fn preview_renders_markdown_and_strips_raw_html_and_script_links() {
    let (_f, app, session) = logged_in().await;
    let body = "**bold** <script>alert(1)</script> [x](javascript:alert(1))";
    let page = session
        .post(&app, "/_markdown/preview", &[("repo", "team/proj"), ("body", body)])
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("<strong>bold</strong>"), "{}", page.body);
    assert!(!page.body.contains("<script"), "{}", page.body);
    assert!(!page.body.contains("javascript:"), "{}", page.body);
}

#[tokio::test]
async fn preview_links_only_issues_that_exist() {
    let (f, app, session) = logged_in().await;
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "First", "b", "alice")
        .await
        .unwrap();
    let page = session
        .post(
            &app,
            "/_markdown/preview",
            &[("repo", "team/proj"), ("body", "see #1 and #99")],
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("number=1"), "{}", page.body);
    assert!(!page.body.contains("number=99"), "{}", page.body);
}

#[tokio::test]
async fn preview_refuses_an_anonymous_caller() {
    let (_f, app, _session) = logged_in().await;
    let page = post_form(
        &app,
        "/_markdown/preview",
        None,
        &[("repo", "team/proj"), ("body", "x")],
    )
    .await;
    assert_eq!(page.status, StatusCode::UNAUTHORIZED, "{}", page.body);
}

#[tokio::test]
async fn preview_refuses_a_missing_csrf_token() {
    let (_f, app, session) = logged_in().await;
    let page = post_form(
        &app,
        "/_markdown/preview",
        Some(&session.cookie),
        &[("repo", "team/proj"), ("body", "x")],
    )
    .await;
    assert!(page.status.is_client_error(), "{}", page.status);
    assert!(!page.body.contains("<p>x</p>"), "{}", page.body);
}

#[tokio::test]
async fn preview_refuses_a_repo_the_caller_cannot_see() {
    let (_f, app, session) = logged_in().await;
    let page = session
        .post(&app, "/_markdown/preview", &[("repo", "team/nope"), ("body", "x")])
        .await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
}

#[tokio::test]
async fn preview_caps_the_input_size() {
    let (_f, app, session) = logged_in().await;
    let big = "a".repeat(64 * 1024 + 1);
    let page = session
        .post(
            &app,
            "/_markdown/preview",
            &[("repo", "team/proj"), ("body", big.as_str())],
        )
        .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
}

#[tokio::test]
async fn issue_forms_carry_the_composer_hooks_and_script() {
    let (f, app, session) = logged_in().await;
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "First", "b", "alice")
        .await
        .unwrap();
    let new = session.get(&app, "/team/proj?view=new_issue").await;
    assert_eq!(new.status, StatusCode::OK, "{}", new.body);
    let detail = session.get(&app, "/team/proj?view=issue&number=1").await;
    assert_eq!(detail.status, StatusCode::OK, "{}", detail.body);
    let edit = session.get(&app, "/team/proj?view=issue&number=1&edit=1").await;
    assert_eq!(edit.status, StatusCode::OK, "{}", edit.body);
    for html in [&new.body, &detail.body, &edit.body] {
        assert!(html.contains("data-composer"), "{html}");
        assert!(html.contains(r#"name="body""#), "{html}");
        assert!(html.contains("/_assets/composer.js"), "{html}");
    }
    assert!(new.body.contains(r#"id="issue-body""#), "{}", new.body);
    assert!(detail.body.contains(r#"id="comment-body""#), "{}", detail.body);
    assert!(edit.body.contains(r#"id="issue-edit-body""#), "{}", edit.body);
}

#[tokio::test]
async fn composer_js_is_served_as_a_script() {
    let (_f, app, _session) = logged_in().await;
    let page = Session::get_as(&app, "/_assets/composer.js", None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("textarea[data-composer]"));
}

/// The language choice sits among the toolbar's buttons, not on a row of its own.
#[tokio::test]
async fn the_toolbar_language_choice_is_only_as_wide_as_its_names() {
    let dir = tempfile::tempdir().unwrap();
    let app = gitquarry_webui::webui::router(std::sync::Arc::new(gitquarry_test_support::ctx(dir.path())));

    let css = gitquarry_test_support::Session::get_as(&app, "/_assets/style.css", None)
        .await
        .body;

    assert!(css.contains(".composer-toolbar .composer-language { width: 6rem;"));
}

/// Every tool is drawn, each with its own shape, and still named for those who
/// do not see it.
#[tokio::test]
async fn the_toolbar_tools_are_icons_with_a_name_and_a_tooltip() {
    let (_f, app, _session) = logged_in().await;
    let script = Session::get_as(&app, "/_assets/composer.js", None).await.body;

    let tools = [
        "h1",
        "h2",
        "h3",
        "bold",
        "italic",
        "strike",
        "code",
        "link",
        "image",
        "list",
        "numbered",
        "task",
        "quote",
        "codeblock",
        "table",
        "details",
    ];
    let shapes: std::collections::HashSet<&str> = tools
        .iter()
        .map(|tool| {
            let (_, entry) = script
                .split_once(&format!("{{ id: \"{tool}\","))
                .unwrap_or_else(|| panic!("no tool {tool}"));
            let entry = entry.lines().next().unwrap_or_default();
            let (_, shape) = entry
                .split_once("icon: \"")
                .unwrap_or_else(|| panic!("{tool} has no icon: {entry}"));
            shape.split('"').next().unwrap_or_default()
        })
        .collect();

    assert_eq!(shapes.len(), tools.len());
    assert!(script.contains(r#"title: label(tool.id) + hint(tool), "aria-label": label(tool.id)"#));
    assert!(script.contains(r#"stroke: "currentColor""#));
}

/// Previews `body` as alice and returns the fragment.
async fn preview(body: &str) -> String {
    let (_f, app, session) = logged_in().await;
    let page = session
        .post(&app, "/_markdown/preview", &[("repo", "team/proj"), ("body", body)])
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

#[tokio::test]
async fn a_mentioned_user_links_to_the_profile_with_or_without_an_account() {
    let html = preview("ask @alice, @john_doe or **@nobody**.").await;
    for name in ["alice", "john_doe", "nobody"] {
        let link = format!(r#"<a href="/_profile/{name}">@{name}</a>"#);
        assert!(html.contains(&link), "{html}");
    }
}

#[tokio::test]
async fn code_links_addresses_and_packages_mention_no_user() {
    let body =
        "`@alice` [@alice](https://example.com/x) me@example.com @types/node\n\n```\n@alice\n```\n\n    @alice\n";
    let html = preview(body).await;
    assert!(!html.contains("/_profile/"), "{html}");
}

#[tokio::test]
async fn a_body_links_no_more_users_than_it_can_mention() {
    let max = gitquarry_wire::mentions::MAX_USER_MENTIONS_PER_TEXT;
    let body: String = (0..max + 5).map(|n| format!("- @user{n}\n")).collect();
    let html = preview(&body).await;
    assert_eq!(html.matches("/_profile/").count(), max, "{html}");
}

#[tokio::test]
async fn the_issue_page_links_users_in_the_body_and_the_comments() {
    let (f, app, session) = logged_in().await;
    gitquarry_tracker::domain::issue::create(&f.tracker, &f.target, "First", "for @bodyuser", "alice")
        .await
        .unwrap();
    let sees = gitquarry_wire::tracker::Viewer::public();
    let locale = gitquarry_i18n::Locale::En;
    gitquarry_tracker::domain::issue::add_comment(&f.tracker, &f.target, &sees, 1, "alice", "and @commentuser", locale)
        .await
        .unwrap();
    let page = session.get(&app, "/team/proj?view=issue&number=1").await;
    for name in ["bodyuser", "commentuser"] {
        let link = format!(r#"<a href="/_profile/{name}">@{name}</a>"#);
        assert!(page.body.contains(&link), "{}", page.body);
    }
}
