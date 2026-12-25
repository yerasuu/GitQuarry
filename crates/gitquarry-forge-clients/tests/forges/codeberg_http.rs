//! Codeberg/Gitea rate limits through the shared HTTP layer: no
//! `x-ratelimit-*` headers, so a 429 or a 403 saying "rate limit" is all
//! there is to go on, unless the instance sends `retry-after`.

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use gitquarry_forge_clients::codeberg::CodebergForge;
use gitquarry_forge_clients::{ForgeApi, ForgeError, Pacing};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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

fn pr_json() -> serde_json::Value {
    serde_json::json!({
        "number": 7, "title": "t", "body": "b", "state": "open", "merged": false,
        "user": {"login": "alice"}, "head": {"ref": "feature"}, "base": {"ref": "main"},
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
                return (StatusCode::TOO_MANY_REQUESTS, headers, "slow down").into_response();
            }
            axum::Json(pr_json()).into_response()
        })
    };
    let url = serve(app).await;
    let forge = CodebergForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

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
async fn a_bare_429_asks_for_longer_than_the_inline_wait_and_is_reported() {
    let hits = Arc::new(Mutex::new(0u32));
    let app = {
        let hits = hits.clone();
        axum::Router::new().fallback(move || async move {
            *hits.lock().unwrap() += 1;
            (StatusCode::TOO_MANY_REQUESTS, "slow down").into_response()
        })
    };
    let url = serve(app).await;
    let forge = CodebergForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let started = Instant::now();
    let err = forge.get_merge_request(7).await.unwrap_err();

    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(matches!(
        err.downcast_ref::<ForgeError>(),
        Some(ForgeError::RateLimited { .. })
    ));
    assert_eq!(*hits.lock().unwrap(), 1);
}

#[tokio::test]
async fn a_403_is_a_rate_limit_only_when_it_says_so() {
    let app = axum::Router::new().fallback(|req: axum::extract::Request| async move {
        if req.uri().path().ends_with("/pulls/1") {
            return (StatusCode::FORBIDDEN, "user has exceeded the rate limit").into_response();
        }
        (StatusCode::FORBIDDEN, "token does not have required scope").into_response()
    });
    let url = serve(app).await;
    let forge = CodebergForge::with_pacing(&url, "tok", quick_pacing()).unwrap();

    let limited = forge.get_merge_request(1).await.unwrap_err();
    assert!(matches!(
        limited.downcast_ref::<ForgeError>(),
        Some(ForgeError::RateLimited { .. })
    ));
    let denied = forge.get_merge_request(2).await.unwrap_err();
    assert!(matches!(
        denied.downcast_ref::<ForgeError>(),
        Some(ForgeError::Status { status: 403, .. })
    ));
}
