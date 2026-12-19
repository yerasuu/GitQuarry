//! `/_healthz`, `/_readyz` and `/_metrics`, as a probe or scraper sees them
//! through `webui::router`: unauthenticated GETs, no session.

use axum::http::{StatusCode, header};
use gitquarry_core::app::AppContext;
use gitquarry_test_support::{Session, ctx};
use std::sync::Arc;

/// Content type and body of an anonymous `GET path`, which must be a 200.
async fn get(ctx: &Arc<AppContext>, path: &str) -> (String, String) {
    let page = Session::get_as(&gitquarry_webui::webui::router(Arc::clone(ctx)), path, None).await;
    assert_eq!(page.status, StatusCode::OK, "GET {path}");
    let content_type = page.headers[header::CONTENT_TYPE].to_str().unwrap().to_string();
    (content_type, page.body)
}

#[tokio::test]
async fn healthz_is_a_plain_ok() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    let (content_type, body) = get(&ctx, "/_healthz").await;
    assert_eq!(content_type, "text/plain; charset=utf-8");
    assert_eq!(body, "ok");
}

#[tokio::test]
async fn metrics_includes_every_gauge_with_its_value() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    // Driven to the limiters' own thresholds rather than a hardcoded count,
    // so the gauges read exactly the number of keys pushed past them.
    for username in ["alice", "bob", "carol"] {
        while ctx.login_attempts.penalty(username).is_zero() {
            let _ = ctx.login_attempts.begin(None, username);
        }
    }
    for ip in ["192.0.2.1", "192.0.2.2"] {
        while ctx.git_rate_limiter.check_anonymous(ip) {}
    }

    let (content_type, body) = get(&ctx, "/_metrics").await;
    assert_eq!(content_type, "text/plain; version=0.0.4");
    assert!(body.contains("\ngitquarry_up 1\n"), "{body}");
    assert!(body.contains("\ngitquarry_uptime_seconds "), "{body}");
    assert!(body.contains("\ngitquarry_login_penalised_active 3\n"), "{body}");
    assert!(body.contains("\ngitquarry_git_rate_limited_active 2\n"), "{body}");
    // No version/build label: an unauthenticated endpoint shouldn't hand
    // out the one field that only helps someone matching the instance to a
    // known bug.
    assert!(!body.contains("gitquarry_build_info"), "{body}");
    assert!(!body.contains(env!("CARGO_PKG_VERSION")), "{body}");
}

#[tokio::test]
async fn metrics_zero_lockouts_still_shows_the_gauge() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    let (_, body) = get(&ctx, "/_metrics").await;
    assert!(body.contains("\ngitquarry_login_penalised_active 0\n"), "{body}");
    assert!(body.contains("\ngitquarry_git_rate_limited_active 0\n"), "{body}");
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// `ctx` with its ssh:// listener running, as the server has it once
/// started.
async fn serving(ctx: AppContext) -> Arc<AppContext> {
    let ctx = Arc::new(ctx);
    let port = free_port();
    tokio::spawn({
        let ctx = Arc::clone(&ctx);
        async move { gitquarry_core::git::ssh::run_server(&format!("127.0.0.1:{port}"), ctx).await }
    });
    while tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    ctx
}

/// Status, `Cache-Control` and body of an anonymous `GET /_readyz`.
async fn readyz(ctx: &Arc<AppContext>) -> (StatusCode, String, String) {
    let page = Session::get_as(&gitquarry_webui::webui::router(Arc::clone(ctx)), "/_readyz", None).await;
    let cache_control = page.headers[header::CACHE_CONTROL].to_str().unwrap().to_string();
    (page.status, cache_control, page.body)
}

#[tokio::test]
async fn readyz_is_a_plain_ok_once_started() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = serving(ctx(dir.path())).await;
    assert_eq!(
        readyz(&ctx).await,
        (StatusCode::OK, "no-store".to_string(), "ok".to_string())
    );
}

#[tokio::test]
async fn readyz_names_only_the_reason_code_when_not_ready() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    assert_eq!(
        readyz(&ctx).await,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "no-store".to_string(),
            "not ready: ssh".to_string()
        )
    );
}

/// The detail of a storage failure (the key read, the decrypt error) goes
/// to the log; the anonymous caller gets the reason code alone.
#[tokio::test]
async fn readyz_keeps_a_storage_failure_detail_out_of_the_body() {
    let dir = tempfile::tempdir().unwrap();
    let other_dir = tempfile::tempdir().unwrap();
    let base = ctx(dir.path());
    gitquarry_core::storage::settings::put_settings(base.backend.as_ref(), &Default::default(), None, &base.cipher)
        .await
        .unwrap();
    let other_backend = gitquarry_test_support::backend(other_dir.path());
    let other = gitquarry_core::crypto::bootstrap::get_or_create_cipher(other_backend.as_ref(), "another passphrase")
        .await
        .unwrap();
    let ctx = serving(AppContext {
        cipher: Arc::new(other),
        ..base
    })
    .await;
    let (status, _, body) = readyz(&ctx).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body, "not ready: cipher");
}
