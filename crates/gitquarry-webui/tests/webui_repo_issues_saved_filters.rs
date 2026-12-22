#![cfg(feature = "tracker")]
//! Saved filters on the issue list: saving the active query, listing and
//! deleting them, the cap, refused queries and per-user isolation, driven
//! through `webui::router` against a real tracker.

use axum::http::StatusCode;
use gitquarry_test_support::{Page, Session, TrackerFixture, post_form, tracker_fixture};
use std::sync::Arc;

async fn session_for(f: &TrackerFixture, app: &axum::Router, name: &str) -> Session {
    gitquarry_test_support::user(&f.ctx, name, false).await;
    Session::login(app, name).await
}

async fn save(app: &axum::Router, s: &Session, name: &str, q: &str) -> Page {
    s.post(
        app,
        "/_issues/filters",
        &[("repo", "team/proj"), ("name", name), ("q", q)],
    )
    .await
}

fn flash(page: &Page) -> (bool, String) {
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let cookie = page.cookie("gq_flash");
    let (tag, encoded) = cookie.trim_start_matches("gq_flash=").split_at(1);
    let text: String = form_urlencoded::parse(format!("x={encoded}").as_bytes())
        .map(|(_, v)| v.into_owned())
        .collect();
    (tag == "o", text)
}

async fn list(app: &axum::Router, s: Option<&Session>, q: &str) -> String {
    let path = format!("/team/proj?view=issues{q}");
    let page = match s {
        Some(s) => s.get(app, &path).await,
        None => Session::get_as(app, &path, None).await,
    };
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    page.body
}

#[tokio::test]
async fn a_saved_filter_is_listed_as_a_link_and_deleted() {
    let f = tracker_fixture(&[]).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let alice = session_for(&f, &app, "alice").await;

    let with_q = list(&app, Some(&alice), "&q=label%3Abug").await;
    assert!(with_q.contains(r#"id="saved-filter-form""#), "{with_q}");
    assert!(!list(&app, Some(&alice), "").await.contains("saved-filter-form"));

    let page = save(&app, &alice, "Bugs <b>", "label:bug is:open").await;
    assert_eq!(page.location(), "/team/proj?view=issues&q=label%3Abug%20is%3Aopen");
    assert!(flash(&page).0);

    let body = list(&app, Some(&alice), "").await;
    assert!(body.contains(r#"id="saved-filter-0""#), "{body}");
    assert!(body.contains("q=label%3Abug%20is%3Aopen"), "{body}");
    assert!(body.contains("Bugs &lt;b&gt;"), "{body}");
    assert!(!body.contains("Bugs <b>"), "{body}");

    let page = alice
        .post(
            &app,
            "/_issues/filters/delete",
            &[("repo", "team/proj"), ("name", "Bugs <b>")],
        )
        .await;
    assert!(flash(&page).0);
    assert!(!list(&app, Some(&alice), "").await.contains("saved-filter-0"));
}

#[tokio::test]
async fn another_user_and_anonymous_visitors_see_nothing() {
    let f = tracker_fixture(&[]).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let alice = session_for(&f, &app, "alice").await;
    let bob = session_for(&f, &app, "bob").await;
    save(&app, &alice, "mine", "label:bug").await;

    assert!(list(&app, Some(&alice), "").await.contains("saved-filter-0"));
    assert!(!list(&app, Some(&bob), "").await.contains("saved-filter-0"));
    let anonymous = list(&app, None, "&q=label%3Abug").await;
    assert!(!anonymous.contains("saved-filter"), "{anonymous}");
}

#[tokio::test]
async fn anonymous_posts_go_to_login_and_save_nothing() {
    let f = tracker_fixture(&[]).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    for path in ["/_issues/filters", "/_issues/filters/delete"] {
        let page = post_form(
            &app,
            path,
            None,
            &[("repo", "team/proj"), ("name", "x"), ("q", "label:bug")],
        )
        .await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{path}");
        assert!(page.location().starts_with("/_login"), "{}", page.location());
    }
}

#[tokio::test]
async fn invalid_queries_and_names_are_refused_with_a_message() {
    let f = tracker_fixture(&[]).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let alice = session_for(&f, &app, "alice").await;
    for (name, q) in [("ok", "is:nonsense"), ("", "label:bug"), ("ok", &"a ".repeat(300))] {
        let (ok, text) = flash(&save(&app, &alice, name, q).await);
        assert!(!ok, "{name:?} {q:?}");
        assert!(!text.is_empty());
    }
    assert!(!list(&app, Some(&alice), "").await.contains("saved-filter-0"));
}

#[tokio::test]
async fn the_twenty_first_filter_is_refused() {
    let f = tracker_fixture(&[]).await;
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let alice = session_for(&f, &app, "alice").await;
    for n in 0..20 {
        assert!(flash(&save(&app, &alice, &format!("f{n}"), "label:bug").await).0, "{n}");
    }
    let (ok, text) = flash(&save(&app, &alice, "one too many", "label:bug").await);
    assert!(!ok);
    assert!(text.contains("20"), "{text}");
    assert!(flash(&save(&app, &alice, "f3", "label:docs").await).0);
}
