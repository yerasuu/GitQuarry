//! The `webui::request` line each request leaves in the log.

use axum::body::Body;
use axum::http::{Request, header};
use gitquarry_test_support::{ctx, debug_lines, send};
use std::sync::Arc;
use std::time::Duration;

/// What the request log says while `requests` go through the router. One that
/// has no answer after a moment is dropped, as when its client leaves.
fn logged(requests: Vec<Request<Body>>) -> String {
    let dir = tempfile::tempdir().unwrap();
    debug_lines("webui::request", || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let app = gitquarry_webui::webui::router(Arc::new(ctx(dir.path())));
            for request in requests {
                let _ = tokio::time::timeout(Duration::from_secs(5), send(&app, request)).await;
            }
        });
    })
}

fn get(uri: &str) -> Request<Body> {
    Request::get(uri).body(Body::empty()).unwrap()
}

#[test]
fn a_request_leaves_one_line_with_its_outcome() {
    let log = logged(vec![get("/_healthz")]);
    assert_eq!(log.lines().count(), 1, "{log}");
    for field in ["method=GET", "path=\"/_healthz\"", "status=200", "elapsed_ms="] {
        assert!(log.contains(field), "no {field} in {log}");
    }
}

#[test]
fn no_header_query_or_token_in_the_path_is_logged() {
    let hex = "0123456789abcdef0123456789abcdef01234567";
    let with_headers = Request::get("/_healthz?token=query-marker&code=code-marker")
        .header(header::AUTHORIZATION, "Bearer bearer-marker")
        .header(header::COOKIE, "session=cookie-marker")
        .body(Body::empty())
        .unwrap();
    let log = logged(vec![
        with_headers,
        get(&format!("/_packages/npm/-/user/token/gqpat_{hex}")),
        get(&format!("/gqpat%5F{hex}/x")),
        get(&format!("/token_{hex}.git/info/refs?service=git-upload-pack")),
    ]);
    assert_eq!(log.lines().count(), 4, "{log}");
    assert!(!log.contains("marker") && !log.contains(hex), "{log}");
    assert!(log.contains("path=\"/_packages/npm/-/user/token/[redacted]\""), "{log}");
    assert!(log.contains("path=\"/[redacted].git/info/refs\""), "{log}");
}

#[test]
fn uids_stay_and_an_endless_path_is_cut() {
    let uid = "0123456789abcdef0123456789abcdef";
    let log = logged(vec![
        get(&format!("/_api/v1/repos/{uid}")),
        get(&format!("/{}", "ab/".repeat(2000))),
    ]);
    assert_eq!(log.lines().count(), 2, "{log}");
    assert!(log.contains(uid), "{log}");
    assert!(log.lines().all(|line| line.len() < 600), "{log}");
}

#[test]
fn a_client_that_leaves_before_the_answer_is_logged_without_a_status() {
    let never_ends = Body::from_stream(futures::stream::pending::<Result<Vec<u8>, std::io::Error>>());
    let request = Request::post("/_login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(never_ends)
        .unwrap();
    let log = logged(vec![request]);
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(log.contains("path=\"/_login\"") && !log.contains("status="), "{log}");
}
