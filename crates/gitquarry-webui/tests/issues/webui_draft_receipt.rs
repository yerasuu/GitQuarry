#![cfg(feature = "tracker")]
//! The cookie that tells `app.js` a submitted text was taken, so that its draft
//! can go. It must be missing from every answer that did not store the text.

use axum::http::{StatusCode, header};
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, TrackerFixture, post_form, tracker_fixture};
use gitquarry_tracker::domain::issue;
use std::sync::Arc;

async fn with_an_issue() -> (TrackerFixture, axum::Router, Session) {
    let f = tracker_fixture(&[]).await;
    gitquarry_test_support::user(&f.ctx, "alice", false).await;
    let _ = user::set_repo_perm(&f.ctx, "alice", "team/proj", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    issue::create(&f.tracker, &f.target, "First", "b", "alice")
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    let session = Session::login(&app, "alice").await;
    (f, app, session)
}

fn receipts(page: &Page) -> Vec<&str> {
    page.headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|cookie| cookie.to_str().unwrap())
        .filter(|cookie| cookie.starts_with("gq_draft_"))
        .collect()
}

const COMMENT: [(&str, &str); 3] = [("repo", "team/proj"), ("number", "1"), ("body", "text")];

#[tokio::test]
async fn an_accepted_text_gets_a_receipt_scripts_can_read() {
    let (_f, app, session) = with_an_issue().await;
    for (path, fields) in [
        ("/_issues/comment", &COMMENT[..]),
        (
            "/_issues",
            &[("repo", "team/proj"), ("title", "Second"), ("body", "text")],
        ),
    ] {
        let page = session.post(&app, &format!("{path}?draft=abc123"), fields).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{path}: {}", page.body);
        let receipts = receipts(&page);
        assert_eq!(receipts.len(), 1, "{path}: {receipts:?}");
        assert!(receipts[0].starts_with("gq_draft_abc123=1;"), "{path}: {receipts:?}");
        assert!(!receipts[0].contains("HttpOnly"), "{path}: {receipts:?}");
    }
}

#[tokio::test]
async fn a_refused_text_gets_no_receipt() {
    let (_f, app, session) = with_an_issue().await;
    let blank = [("repo", "team/proj"), ("number", "1"), ("body", " ")];
    let stale = [
        ("repo", "team/proj"),
        ("number", "1"),
        ("title", "First"),
        ("body", "text"),
        ("version", "\"stale\""),
    ];
    let untitled = [("repo", "team/proj"), ("title", ""), ("body", "text")];
    for (path, fields, status) in [
        ("/_issues/comment", &blank[..], StatusCode::SEE_OTHER),
        ("/_issues/edit", &stale, StatusCode::SEE_OTHER),
        ("/_issues", &untitled, StatusCode::OK),
    ] {
        let page = session.post(&app, &format!("{path}?draft=abc123"), fields).await;
        assert_eq!(page.status, status, "{path}: {}", page.body);
        assert!(receipts(&page).is_empty(), "{path}: {:?}", page.headers);
    }

    let expired = post_form(&app, "/_issues/comment?draft=abc123", None, &COMMENT).await;
    assert_eq!(expired.status, StatusCode::SEE_OTHER, "{}", expired.body);
    assert!(expired.location().starts_with("/_login"), "{}", expired.location());
    assert!(receipts(&expired).is_empty(), "{:?}", expired.headers);

    let forged = post_form(&app, "/_issues/comment?draft=abc123", Some(&session.cookie), &COMMENT).await;
    assert!(forged.status.is_client_error(), "{}", forged.status);
    assert!(receipts(&forged).is_empty(), "{:?}", forged.headers);
}

#[tokio::test]
async fn an_id_that_could_alter_the_cookie_gets_no_receipt() {
    let (_f, app, session) = with_an_issue().await;
    let long = "a".repeat(33);
    for id in ["", "a%3Bb", "a%3D1", "a%0D%0Ab", "%C3%B1", &long] {
        let page = session
            .post(&app, &format!("/_issues/comment?draft={id}"), &COMMENT)
            .await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{id}: {}", page.body);
        assert!(receipts(&page).is_empty(), "{id}: {:?}", page.headers);
    }
}
