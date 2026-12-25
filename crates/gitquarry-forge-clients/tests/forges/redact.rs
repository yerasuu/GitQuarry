// kb #290: a hostile forge echoing the Authorization header back inside
// its error body must not leak the token into the returned error.

use axum::http::{HeaderMap, StatusCode};
use gitquarry_forge_clients::ForgeApi;
use gitquarry_forge_clients::github::GitHubForge;
use std::sync::Arc;
use tokio::sync::Mutex;

#[tokio::test]
async fn a_forge_echoing_the_header_leaks_no_token() {
    let seen: Arc<Mutex<Option<String>>> = Arc::default();
    let app = {
        let seen = seen.clone();
        axum::Router::new().route(
            "/api/v3/repos/o/r/pulls",
            axum::routing::get(move |headers: HeaderMap| async move {
                *seen.lock().await = headers
                    .get("Authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let t = seen
                    .lock()
                    .await
                    .clone()
                    .unwrap_or_default()
                    .split_once(' ')
                    .map(|(_, t)| t.to_string())
                    .unwrap_or_default();
                (StatusCode::FORBIDDEN, format!("denied; your bearer {t} echoed back"))
            }),
        )
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let _ = tokio::net::TcpStream::connect(addr).await;

    let token = "super-secret-token";
    let url = format!("http://{addr}/o/r");
    let forge = GitHubForge::new(&url, token).unwrap();
    let err = forge.list_merge_requests(None).await.unwrap_err().to_string();

    assert!(!err.contains(token), "the token leaked into the error: {err}");
    // And the echo made it out with a redaction marker, proving the body
    // was passed through rather than swallowed.
    assert!(err.contains("<redacted>"), "no redaction marker: {err}");
    // The forge really did receive the header.
    assert_eq!(seen.lock().await.as_deref(), Some(format!("Bearer {token}").as_str()));
}
