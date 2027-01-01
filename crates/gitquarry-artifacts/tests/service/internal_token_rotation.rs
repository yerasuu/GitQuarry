//! `internal_token_previous` on the real `gitquarry-artifacts` binary: its
//! listener accepts the current and the previous token and nothing else, and
//! what it sends to core is always the current one.

use gitquarry_test_support::module_process::{ModuleProcess, TOKEN};
use gitquarry_wire::ipc::INTERNAL_TOKEN_HEADER;
use gitquarry_wire::{WIRE_PROTOCOL_VERSION, WIRE_VERSION_HEADER};
use reqwest::StatusCode;
use tokio::sync::mpsc;

const PREVIOUS: &str = "rotation-previous-token";

/// A core that says yes to every permission question asked with [`TOKEN`] and
/// 401 to any other, reporting each token it was sent on `seen`.
async fn fake_core(seen: mpsc::UnboundedSender<String>) -> String {
    let app = axum::Router::new().route(
        "/_internal/artifacts/namespace-permission",
        axum::routing::post(move |headers: axum::http::HeaderMap| {
            let token = headers
                .get(INTERNAL_TOKEN_HEADER)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let _ = seen.send(token.clone());
            async move {
                if token == TOKEN {
                    (StatusCode::OK, axum::Json(serde_json::json!({ "ok": true })))
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        axum::Json(serde_json::json!({ "error": "no" })),
                    )
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/_internal", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn publish(port: u16, token: &str, version: &str) -> StatusCode {
    reqwest::Client::new()
        .put(format!("http://127.0.0.1:{port}/_packages/raw/pkg/{version}/file.txt"))
        .header(INTERNAL_TOKEN_HEADER, token)
        .header(WIRE_VERSION_HEADER, WIRE_PROTOCOL_VERSION)
        .header("x-gitquarry-owner", "user:00000000000000000000000000000000")
        .header("x-gitquarry-caller", "alice")
        .header("x-gitquarry-caller-uid", "00000000000000000000000000000000")
        .header("x-gitquarry-namespace", "alice")
        .body("some bytes")
        .send()
        .await
        .unwrap()
        .status()
}

#[tokio::test(flavor = "multi_thread")]
async fn accepts_both_tokens_and_sends_only_the_current_one() {
    let dir = tempfile::tempdir().unwrap();
    let (seen_tx, mut seen) = mpsc::unbounded_channel();
    let core = fake_core(seen_tx).await;
    let module = ModuleProcess::start(
        env!("CARGO_BIN_EXE_gitquarry-artifacts"),
        "GITQUARRY_ARTIFACTS_CONFIG",
        dir.path(),
        &core,
        &format!("internal_token_previous = \"{PREVIOUS}\""),
    );

    assert_eq!(
        publish(module.port, TOKEN, "1.0.0").await,
        StatusCode::CREATED,
        "{}",
        module.log()
    );
    assert_eq!(
        publish(module.port, PREVIOUS, "1.0.1").await,
        StatusCode::CREATED,
        "{}",
        module.log()
    );
    assert_eq!(
        publish(module.port, "a-third-token", "1.0.2").await,
        StatusCode::UNAUTHORIZED
    );

    let mut sent = Vec::new();
    while let Ok(token) = seen.try_recv() {
        sent.push(token);
    }
    // Each publish is asked about before its body, after it and once it is stored.
    assert_eq!(sent, [TOKEN; 6]);
}
