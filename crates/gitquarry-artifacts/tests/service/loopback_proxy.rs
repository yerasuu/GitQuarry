//! The real `gitquarry-artifacts` binary with a proxy in its environment: what
//! it asks core goes straight there, since the proxy would read the
//! `internal_token` in clear. The other modules build their client for core
//! with the same `gitquarry_wire::ipc::loopback_client`.

use gitquarry_test_support::FakeProxy;
use gitquarry_test_support::module_process::{HeldRequest, ModuleProcess};

#[tokio::test(flavor = "multi_thread")]
async fn calls_to_core_never_go_through_the_proxy_of_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    let app = axum::Router::new().route(
        "/_internal/artifacts/namespace-permission",
        axum::routing::post(|| async { axum::Json(serde_json::json!({ "ok": true })) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let core_url = format!("http://{}/_internal", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let proxy = FakeProxy::start();
    let module = ModuleProcess::start_with_env(
        env!("CARGO_BIN_EXE_gitquarry-artifacts"),
        "GITQUARRY_ARTIFACTS_CONFIG",
        dir.path(),
        &core_url,
        "",
        &proxy.env(),
    );

    let body = b"some bytes";
    let response = HeldRequest::open(
        module.port,
        "PUT",
        "/_packages/raw/pkg/1.0.0/file.txt",
        "x-gitquarry-owner: user:00000000000000000000000000000000\r\n\
         x-gitquarry-caller: alice\r\nx-gitquarry-caller-uid: 00000000000000000000000000000000\r\n\
         x-gitquarry-namespace: alice\r\n",
        body,
        body.len(),
    )
    .finish();

    assert_eq!(proxy.requests(), [""; 0], "the proxy saw the call to core");
    assert!(response.starts_with("HTTP/1.1 201"), "{response:?}\n{}", module.log());
}
