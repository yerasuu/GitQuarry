//! GitLab's rate limits through the shared HTTP layer: `retry-after` on a
//! 429, and the unprefixed `ratelimit-*` headers (reset as an epoch).

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use gitquarry_forge_clients::gitlab::GitLabForge;
use gitquarry_forge_clients::{ForgeApi, ForgeError, Pacing};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn quick_pacing() -> Pacing {
    Pacing {
        min_write_gap: Duration::ZERO,
        max_attempts: 4,
        max_inline_wait: Duration::from_secs(5),
    }
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/acme/demo")
}

fn mr_json() -> serde_json::Value {
    serde_json::json!({
        "iid": 7, "title": "t", "description": "b", "state": "opened",
        "author": {"username": "alice"}, "source_branch": "feature", "target_branch": "main",
        "created_at": "2024-01-01T00:00:00Z", "updated_at": "2024-01-02T00:00:00Z",
    })
}

#[tokio::test]
async fn a_429_with_retry_after_is_waited_out_and_retried() {
    let hits = Arc::new(Mutex::new(0u32));
    let app = {
        let hits = hits.clone();
        axum::Router::new().fallback(move || async move {
            let attempt = {
                let mut hits = hits.lock().unwrap();
                *hits += 1;
                *hits
            };
            if attempt == 1 {
                let mut headers = HeaderMap::new();
                headers.insert("retry-after", HeaderValue::from_static("1"));
                return (StatusCode::TOO_MANY_REQUESTS, headers, "Retry later").into_response();
            }
            axum::Json(mr_json()).into_response()
        })
    };
    let url = serve(app).await;
    let forge = GitLabForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let started = Instant::now();
    let mr = forge.get_merge_request(7).await.unwrap().unwrap();

    assert_eq!(mr.number, 7);
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "retry-after was not honoured"
    );
    assert_eq!(*hits.lock().unwrap(), 2);
}

#[tokio::test]
async fn an_exhausted_quota_resetting_later_comes_back_without_sleeping() {
    let reset = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 7200;
    let hits = Arc::new(Mutex::new(0u32));
    let app = {
        let hits = hits.clone();
        axum::Router::new().fallback(move || async move {
            *hits.lock().unwrap() += 1;
            let mut headers = HeaderMap::new();
            headers.insert("ratelimit-remaining", HeaderValue::from_static("0"));
            headers.insert("ratelimit-reset", HeaderValue::from(reset));
            (StatusCode::TOO_MANY_REQUESTS, headers, "Retry later").into_response()
        })
    };
    let url = serve(app).await;
    let forge = GitLabForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let started = Instant::now();
    let err = forge.get_merge_request(7).await.unwrap_err();

    assert!(started.elapsed() < Duration::from_secs(5));
    match err.downcast_ref::<ForgeError>() {
        Some(ForgeError::RateLimited { until }) => {
            let at = until.duration_since(UNIX_EPOCH).unwrap().as_secs();
            assert!(
                at + 5 >= reset && at <= reset + 5,
                "until {at} is not the reset {reset}"
            );
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert_eq!(*hits.lock().unwrap(), 1);
}

#[tokio::test]
async fn a_missing_mr_is_none_and_a_403_without_a_limit_is_a_status_error() {
    let app = axum::Router::new().fallback(|req: axum::extract::Request| async move {
        if req.uri().path().ends_with("/merge_requests/404") {
            return StatusCode::NOT_FOUND.into_response();
        }
        (StatusCode::FORBIDDEN, "insufficient_scope").into_response()
    });
    let url = serve(app).await;
    let forge = GitLabForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    assert!(forge.get_merge_request(404).await.unwrap().is_none());
    let err = forge.get_merge_request(7).await.unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ForgeError>(),
        Some(ForgeError::Status { status: 403, .. })
    ));
}
