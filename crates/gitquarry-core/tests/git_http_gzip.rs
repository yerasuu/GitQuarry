//! A gzip bomb sent to `git-upload-pack`, alone in its own test binary:
//! the assertion reads the process's peak RSS (`VmHWM`), which any test
//! running beside it would pollute.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::storage::entities::Visibility;
use std::io::Write;
use std::sync::Arc;

/// Peak resident set of this process so far, in bytes.
fn peak_rss() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmHWM:")).unwrap();
    let kib: u64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    kib * 1024
}

/// Anonymous upload-pack on a public repo is the cheapest place to send
/// one. The body goes over as a single chunk of a few hundred KiB, what
/// hyper hands over from a socket at most; deflate turns it into 200 MiB of
/// zeros, which must reach git in small runs instead of one buffer.
#[tokio::test]
async fn a_gzip_bomb_never_inflates_whole_into_memory() {
    const DECODED: usize = 200 << 20;
    const LIMIT: u64 = 64 << 20;

    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let resolved = gitquarry_test_support::repo(&ctx, "acme/demo").await;
    let (mut config, etag) =
        gitquarry_core::storage::settings::get_repo_config(ctx.backend().as_ref(), resolved.uid.as_str(), &ctx.cipher)
            .await
            .unwrap();
    config.visibility = Visibility::Public;
    let _ = gitquarry_core::storage::settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    let work = gitquarry_test_support::Work::new().await;
    work.commit(&[("a.txt", "a\n")], "initial commit").await;
    work.push(&resolved, "refs/heads/main").await;

    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let zeros = vec![0u8; 1 << 20];
    for _ in 0..DECODED / zeros.len() {
        encoder.write_all(&zeros).unwrap();
    }
    let bomb = encoder.finish().unwrap();
    drop(zeros);

    let app = axum::Router::new()
        .fallback(|| async { StatusCode::IM_A_TEAPOT })
        .layer(axum::middleware::from_fn_with_state(
            Arc::new(ctx),
            gitquarry_core::git::http::middleware,
        ));
    let request = Request::post("/acme/demo/git-upload-pack")
        .header(header::CONTENT_TYPE, "application/x-git-upload-pack-request")
        .header(header::CONTENT_ENCODING, "gzip")
        .body(Body::from(bomb))
        .unwrap();

    let before = peak_rss();
    let page = gitquarry_test_support::send(&app, request).await;
    assert_ne!(page.status, StatusCode::IM_A_TEAPOT);
    // The request is fed to git from a task of its own; give it time to
    // finish, or to fail, before reading the peak.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let grown = peak_rss().saturating_sub(before);
    assert!(grown < LIMIT, "peak RSS grew by {} MiB", grown >> 20);
}
