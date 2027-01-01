//! An npm publish's tarball goes from the body to disk without ever being
//! whole in memory. Its own test binary, so no other test shares the
//! process whose peak memory it reads.
//!
//! The owner's quota is smaller than the tarball, so the publish stops at
//! the quota check: after the body is spooled, decoded and checked against
//! its declared hashes, before any upload. What is measured is the publish
//! route itself; the redb backend reads a whole object into memory to store
//! it, which is s3db's to bound, not this route's.

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use gitquarry_artifacts::config::Limits;
use gitquarry_artifacts::core_client::CoreClient;
use gitquarry_artifacts::state::ArtifactsState;
use gitquarry_artifacts::web::router;
use gitquarry_wire::artifacts::{CALLER_HEADER, CALLER_UID_HEADER, NAMESPACE_HEADER, OWNER_HEADER};
use gitquarry_wire::ipc::{AcceptedTokens, INTERNAL_TOKEN_HEADER};
use gitquarry_wire::{WIRE_PROTOCOL_VERSION, WIRE_VERSION_HEADER};
use s3db::{LocalBackend, LocalEngine, LocalParams};
use sha1::{Digest, Sha1};
use sha2::Sha512;
use std::sync::Arc;
use tower::ServiceExt;

const TOKEN: &str = "internal secret";
const TARBALL_BYTES: usize = 24 << 20;
/// A multiple of 3, so each chunk encodes to base64 without padding and the
/// encoded chunks concatenate to the encoding of the whole tarball.
const CHUNK_BYTES: usize = 3 << 16;

fn chunk(index: usize) -> Vec<u8> {
    let start = index * CHUNK_BYTES;
    let end = (start + CHUNK_BYTES).min(TARBALL_BYTES);
    (start..end).map(|i| (i.wrapping_mul(31) % 251) as u8).collect()
}

fn chunk_count() -> usize {
    TARBALL_BYTES.div_ceil(CHUNK_BYTES)
}

async fn fake_core() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/_internal/artifacts/namespace-permission",
        post(|| async { axum::Json(serde_json::json!({ "ok": true })) }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/_internal")
}

/// `VmRSS` or `VmHWM` from `/proc/self/status`, in bytes; `None` off Linux.
fn proc_status_bytes(field: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with(field))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}

/// Writing 5 to `clear_refs` resets the peak RSS to the current one
/// ([proc(5)](https://man7.org/linux/man-pages/man5/proc_pid_clear_refs.5.html)).
fn reset_peak() -> bool {
    std::fs::write("/proc/self/clear_refs", "5").is_ok()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_publish_never_holds_its_tarball_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let backend = LocalBackend::new(&LocalParams::new(dir.path().to_string_lossy(), LocalEngine::Redb));
    let cipher = s3db_crypto::Cipher::derive("test passphrase", &[7u8; s3db_crypto::SALT_LEN]).unwrap();
    let limits = Limits {
        max_blob_bytes: 32 << 20,
        quota_bytes: 1 << 20,
        max_versions_per_package: 10,
        max_packument_bytes: 1 << 20,
        max_concurrent_downloads: 1,
        max_concurrent_publishes: 1,
        download_idle_timeout_secs: 60,
    };
    let state = Arc::new(ArtifactsState::new(
        Arc::new(backend),
        Arc::new(cipher),
        CoreClient::new(fake_core().await, TOKEN.to_string()).unwrap(),
        limits,
        AcceptedTokens::new(TOKEN.to_string(), None),
    ));
    let app = router(state);

    let mut sha1 = Sha1::new();
    let mut sha512 = Sha512::new();
    for index in 0..chunk_count() {
        let bytes = chunk(index);
        sha1.update(&bytes);
        sha512.update(&bytes);
    }
    let shasum: String = sha1.finalize().iter().map(|b| format!("{b:02x}")).collect();
    let integrity = format!("sha512-{}", STANDARD.encode(sha512.finalize()));
    let head = format!(
        r#"{{"_id":"big","name":"big","dist-tags":{{"latest":"1.0.0"}},"versions":{{"1.0.0":{{"name":"big","version":"1.0.0","dist":{{"shasum":"{shasum}","integrity":"{integrity}"}}}}}},"_attachments":{{"big-1.0.0.tgz":{{"content_type":"application/octet-stream","data":""#
    );
    let tail = format!(r#"","length":{TARBALL_BYTES}}}}}}}"#);
    let parts = std::iter::once(head.into_bytes())
        .chain((0..chunk_count()).map(|index| STANDARD.encode(chunk(index)).into_bytes()))
        .chain(std::iter::once(tail.into_bytes()))
        .map(|part| Ok::<_, std::convert::Infallible>(Bytes::from(part)));
    let request = Request::builder()
        .method(Method::PUT)
        .uri("/_packages/npm/big")
        .header(INTERNAL_TOKEN_HEADER, TOKEN)
        .header(WIRE_VERSION_HEADER, WIRE_PROTOCOL_VERSION)
        .header(OWNER_HEADER, format!("user:{}", "a".repeat(32)))
        .header(NAMESPACE_HEADER, "alice")
        .header(CALLER_HEADER, "alice")
        .header(CALLER_UID_HEADER, "a".repeat(32))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from_stream(futures::stream::iter(parts)))
        .unwrap();

    let Some(before) = proc_status_bytes("VmRSS:").filter(|_| reset_peak()) else {
        eprintln!("no /proc/self peak RSS to read here; skipped");
        return;
    };
    let response = app.oneshot(request).await.unwrap();
    let peak = proc_status_bytes("VmHWM:").unwrap();

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["code"], "quota_exceeded", "{body}");
    let grown = peak.saturating_sub(before);
    assert!(
        grown < TARBALL_BYTES as u64,
        "peak RSS grew by {grown} bytes publishing a {TARBALL_BYTES}-byte tarball"
    );
}
