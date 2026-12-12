//! Core's loopback listener for a module, built from `gitquarry.toml` as
//! startup builds it, during a rotation: `internal_token` and
//! `internal_token_previous` both open it, any other token doesn't.

use gitquarry_core::config::Config;
use gitquarry_wire::ipc::SignedRequestBuilderExt;
use reqwest::StatusCode;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn the_tracker_listener_accepts_the_current_and_the_previous_token() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &path,
        r#"
        [buckets.main]
        driver = "local"
        bucket = "/tmp/gq"
        passphrase = "hunter2"

        [tracker]
        internal_bind = "127.0.0.1:1"
        internal_token = "new-token"
        internal_token_previous = "old-token"
        tracker_url = "http://127.0.0.1:2"
        "#,
    )
    .unwrap();
    let accepted = Config::load_from(&path).unwrap().tracker().unwrap().accepted_tokens();

    let bucket = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(bucket.path()));
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    tokio::spawn(async move {
        gitquarry_core::tracker_api::run_server(&format!("127.0.0.1:{port}"), ctx, accepted)
            .await
            .unwrap();
    });
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let status = |token: &'static str| async move {
        reqwest::Client::new()
            .get(format!(
                "http://127.0.0.1:{port}/_internal/users/exists?username=nobody"
            ))
            .signed(token)
            .send()
            .await
            .unwrap()
            .status()
    };
    assert_eq!(status("new-token").await, StatusCode::OK);
    assert_eq!(status("old-token").await, StatusCode::OK);
    assert_eq!(status("a-third-token").await, StatusCode::UNAUTHORIZED);
}
