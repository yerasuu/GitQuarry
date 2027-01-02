#![cfg(feature = "tracker")]
//! What the web UI shows when the tracker refuses or fails a call: a refusal
//! written for the requester keeps its words, while a token or wire-version
//! fault (a 401, an uncoded 409) and a tracker crash stay in the log.

use axum::Router;
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use gitquarry_core::app::{AppContext, TrackerLink};
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::Session;
use std::sync::Arc;

/// A `team/proj` on an instance whose tracker answers every call with `status`
/// and the JSON error `body`, then a logged-in session on it.
async fn session_against(status: StatusCode, body: &'static str) -> (tempfile::TempDir, Router, Session) {
    let answer = (status, [("content-type", "application/json")], body);
    session_on(
        Router::new().fallback(move || async move { answer.into_response() }),
        None,
    )
    .await
}

/// As [`session_against`], for a tracker that only answers the writes so and has
/// nothing to list. The session holds `perm` on the repo.
async fn session_writing_against(
    status: StatusCode,
    body: &'static str,
    perm: Option<Permission>,
) -> (tempfile::TempDir, Router, Session) {
    let stub = Router::new().fallback(move |method: Method| async move {
        let (status, body) = match method {
            Method::GET => (StatusCode::OK, "[]"),
            _ => (status, body),
        };
        (status, [("content-type", "application/json")], body).into_response()
    });
    session_on(stub, perm).await
}

async fn session_on(stub: Router, perm: Option<Permission>) -> (tempfile::TempDir, Router, Session) {
    let dir = tempfile::tempdir().unwrap();
    let base = gitquarry_test_support::ctx(dir.path());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, stub).await.unwrap();
    });
    let ctx = Arc::new(AppContext {
        tracker: Some(TrackerLink {
            base_url: format!("http://{addr}"),
            internal_token: "unused".to_string(),
            http: reqwest::Client::new(),
        }),
        ..base
    });
    repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    gitquarry_test_support::user(&ctx, "alice", false).await;
    if perm.is_some() {
        let _ = user::set_repo_perm(&ctx, "alice", "team/proj", perm, Locale::En)
            .await
            .unwrap();
    }
    let app = gitquarry_webui::webui::router(ctx);
    let session = Session::login(&app, "alice").await;
    (dir, app, session)
}

const SUGGEST: &str = "/_issues/suggest?repo=team/proj&q=";

#[tokio::test]
async fn a_token_or_version_fault_is_not_echoed_to_the_user() {
    for (status, body) in [
        (
            StatusCode::UNAUTHORIZED,
            r#"{"error":"internal token mismatch (expected sha256:c0ffee)"}"#,
        ),
        (
            StatusCode::CONFLICT,
            r#"{"error":"wire version 3 required, got 2 (core 0.6.1)"}"#,
        ),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":"s3 bucket gq-prod unreachable at 10.0.0.7"}"#,
        ),
    ] {
        let (_dir, app, session) = session_against(status, body).await;
        let page = session.get(&app, SUGGEST).await;
        assert!(page.status.is_server_error(), "{status}: {} {}", page.status, page.body);
        for secret in ["token", "sha256", "wire version", "bucket", "10.0.0.7", "core 0.6.1"] {
            assert!(!page.body.contains(secret), "{status} leaked {secret:?}: {}", page.body);
        }
    }
}

#[tokio::test]
async fn a_refusal_written_for_the_user_keeps_its_message() {
    for (status, body, expected) in [
        (
            StatusCode::BAD_REQUEST,
            r#"{"error":"title is empty"}"#,
            StatusCode::BAD_REQUEST,
        ),
        (
            StatusCode::FORBIDDEN,
            r#"{"error":"needs developer"}"#,
            StatusCode::FORBIDDEN,
        ),
        (
            StatusCode::CONFLICT,
            r#"{"error":"edited meanwhile","code":"edit_conflict"}"#,
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (_dir, app, session) = session_against(status, body).await;
        let page = session.get(&app, SUGGEST).await;
        assert_eq!(page.status, expected, "{status}: {}", page.body);
        let message = body.split('"').nth(3).unwrap();
        assert!(page.body.contains(message), "{status}: {}", page.body);
    }
}

const MISMATCH: (StatusCode, &str) = (
    StatusCode::UNAUTHORIZED,
    r#"{"error":"internal token mismatch (expected sha256:c0ffee)"}"#,
);
const WIRE: (StatusCode, &str) = (
    StatusCode::CONFLICT,
    r#"{"error":"wire version 3 required, got 2 (core 0.6.1)"}"#,
);

/// The page that has the form again, which shows the reason above it.
#[tokio::test]
async fn the_new_issue_page_tells_a_refusal_and_keeps_a_fault_to_the_log() {
    let form = [("repo", "team/proj"), ("title", "typed before")];
    for (status, body) in [MISMATCH, WIRE] {
        let (_dir, app, session) = session_writing_against(status, body, None).await;
        let page = session.post(&app, "/_issues", &form).await;
        for secret in ["mismatch", "sha256", "wire version", "core 0.6.1"] {
            assert!(!page.body.contains(secret), "{status} leaked {secret:?}: {}", page.body);
        }
        for kept in ["internal server error", "typed before"] {
            assert!(page.body.contains(kept), "{status} without {kept:?}: {}", page.body);
        }
    }
    let (_dir, app, session) =
        session_writing_against(StatusCode::BAD_REQUEST, r#"{"error":"title is too long"}"#, None).await;
    let page = session.post(&app, "/_issues", &form).await;
    assert!(page.body.contains("title is too long"), "{}", page.body);
    assert!(page.body.contains("typed before"), "{}", page.body);
}

/// The notice that names each issue left as it was, and why.
#[tokio::test]
async fn a_bulk_action_tells_a_refusal_and_keeps_a_fault_to_the_log() {
    let form = [("repo", "team/proj"), ("action", "close"), ("numbers", "7")];
    let refusal = (StatusCode::FORBIDDEN, r#"{"error":"needs developer"}"#);
    for ((status, body), told) in [
        (MISMATCH, "#7 (internal server error)"),
        (WIRE, "#7 (internal server error)"),
        (refusal, "#7 (needs developer)"),
    ] {
        let (_dir, app, session) = session_writing_against(status, body, Some(Permission::Developer)).await;
        let page = session.post(&app, "/_issues/bulk", &form).await;
        let cookie = page.cookie("gq_flash");
        let notice: String = form_urlencoded::parse(cookie.as_bytes())
            .map(|(_, value)| value.into_owned())
            .collect();
        assert!(notice.contains(told), "{status}: {notice}");
    }
}
