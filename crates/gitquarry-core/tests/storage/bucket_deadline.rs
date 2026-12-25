//! An S3 endpoint that takes a request and never answers it: the call fails
//! instead of holding its caller for as long as the process lives.

use gitquarry_core::config::BucketConfig;
use gitquarry_core::storage::build_backend;
use s3db::{BackendConfig, S3Params};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// The port of an endpoint that reads every request and answers none, and a
/// message for each request it gets.
async fn silent_endpoint() -> (u16, mpsc::UnboundedReceiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (asked, asks) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let asked = asked.clone();
            tokio::spawn(async move {
                let mut buf = [0; 4096];
                while stream.read(&mut buf).await.is_ok_and(|n| n > 0) {
                    let _ = asked.send(());
                }
            });
        }
    });
    (port, asks)
}

fn bucket(port: u16, local_dir: &std::path::Path) -> BucketConfig {
    BucketConfig {
        backend: BackendConfig::S3(S3Params {
            bucket: "silent".to_string(),
            region: None,
            endpoint_url: Some(format!("http://127.0.0.1:{port}")),
            access_key_id: "id".to_string(),
            secret_access_key: "secret".to_string().into(),
            path_style: true,
            allow_insecure_http: true,
        }),
        passphrase: "passphrase".to_string().into(),
        resilience: s3db::ResilienceConfig {
            local_dir: local_dir.to_path_buf(),
            ..Default::default()
        },
    }
}

/// Runs `call` until the endpoint has its request, then lets only timers move
/// it on, for up to six hours of them.
async fn outlast<T>(asks: &mut mpsc::UnboundedReceiver<()>, call: impl Future<Output = T>) -> T {
    tokio::pin!(call);
    tokio::select! {
        _ = &mut call => panic!("the call ended before the endpoint got its request"),
        asked = asks.recv() => asked.unwrap(),
    }
    tokio::time::pause();
    let ended = tokio::time::timeout(Duration::from_secs(6 * 60 * 60), call).await;
    tokio::time::resume();
    ended.expect("the call waits for the endpoint without a limit")
}

#[tokio::test]
async fn a_read_an_endpoint_never_answers_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (port, mut asks) = silent_endpoint().await;
    let backend = build_backend(&bucket(port, dir.path())).unwrap().backend;
    assert!(outlast(&mut asks, backend.get("a/key")).await.is_err());
}

#[tokio::test]
async fn a_listing_an_endpoint_never_answers_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (port, mut asks) = silent_endpoint().await;
    let backend = build_backend(&bucket(port, dir.path())).unwrap().backend;
    assert!(outlast(&mut asks, backend.list_prefix("a/")).await.is_err());
}

#[tokio::test]
async fn a_download_an_endpoint_never_answers_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (port, mut asks) = silent_endpoint().await;
    let backend = build_backend(&bucket(port, dir.path())).unwrap().backend;
    let dest = dir.path().join("pack");
    assert!(outlast(&mut asks, backend.get_stream("a/pack", &dest)).await.is_err());
}
