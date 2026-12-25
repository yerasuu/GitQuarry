#![cfg(feature = "tracker")]
//! What the web UI shows when the tracker refuses or fails a call: a refusal
//! written for the requester keeps its words, while a token or wire-version
//! fault (a 401, an uncoded 409) and a tracker crash stay in the log.

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use gitquarry_core::app::{AppContext, TrackerLink};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::Session;
use std::sync::Arc;

/// A `team/proj` on an instance whose tracker answers every call with `status`
/// and the JSON error `body`, then a logged-in session on it.
async fn session_against(status: StatusCode, body: &'static str) -> (tempfile::TempDir, Router, Session) {
    let dir = tempfile::tempdir().unwrap();
    let base = gitquarry_test_support::ctx(dir.path());
    let stub = Router::new()
        .fallback(move || async move { (status, [("content-type", "application/json")], body).into_response() });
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
