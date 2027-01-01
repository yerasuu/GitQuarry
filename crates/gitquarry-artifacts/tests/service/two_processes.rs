//! Two real `gitquarry-artifacts` processes on one bucket: whatever one has
//! learnt about the stored versions, a version the other republishes under
//! the same key with a record of the same size keeps its file.

use axum::http::StatusCode;
use axum::routing::post;
use gitquarry_test_support::module_process::{ModuleProcess, TOKEN};
use gitquarry_wire::artifacts::{CALLER_HEADER, CALLER_UID_HEADER, NAMESPACE_HEADER, OWNER_HEADER};
use gitquarry_wire::ipc::INTERNAL_TOKEN_HEADER;
use gitquarry_wire::{WIRE_PROTOCOL_VERSION, WIRE_VERSION_HEADER};
use reqwest::Method;
use std::path::Path;

async fn fake_core() -> String {
    let app = axum::Router::new()
        .route(
            "/_internal/artifacts/namespace-permission",
            post(async || axum::Json(serde_json::json!({ "ok": true }))),
        )
        .route(
            "/_internal/artifacts/package-removal",
            post(async || StatusCode::NO_CONTENT),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/_internal", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

struct Module(ModuleProcess);

impl Module {
    /// Its own config and log in `root/<name>`, the bucket shared.
    fn start(root: &Path, name: &str, core_url: &str) -> Self {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(root.join("shared")).unwrap();
        std::os::unix::fs::symlink(root.join("shared"), dir.join("bucket")).unwrap();
        let exe = env!("CARGO_BIN_EXE_gitquarry-artifacts");
        Module(ModuleProcess::start(
            exe,
            "GITQUARRY_ARTIFACTS_CONFIG",
            &dir,
            core_url,
            "",
        ))
    }

    async fn send(&self, method: Method, path: &str, body: &'static [u8]) -> (StatusCode, Vec<u8>) {
        let response = reqwest::Client::new()
            .request(method, format!("http://127.0.0.1:{}{path}", self.0.port))
            .header(INTERNAL_TOKEN_HEADER, TOKEN)
            .header(WIRE_VERSION_HEADER, WIRE_PROTOCOL_VERSION)
            .header(OWNER_HEADER, format!("user:{}", "a".repeat(32)))
            .header(CALLER_HEADER, "alice")
            .header(CALLER_UID_HEADER, "a".repeat(32))
            .header(NAMESPACE_HEADER, "alice")
            .body(body)
            .send()
            .await
            .unwrap();
        (response.status(), response.bytes().await.unwrap().to_vec())
    }

    async fn publish(&self, name: &str, content: &'static [u8]) {
        let (status, body) = self.send(Method::PUT, &file(name), content).await;
        assert_eq!(status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&body));
    }

    async fn delete(&self, name: &str) {
        let path = format!("/_internal/packages/raw/{name}/versions/1.0.0");
        let (status, body) = self.send(Method::DELETE, &path, b"").await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    }

    async fn assert_serves(&self, name: &str, content: &[u8]) {
        let (status, body) = self.send(Method::GET, &file(name), b"").await;
        let served = (status, String::from_utf8_lossy(&body));
        assert_eq!(served, (StatusCode::OK, String::from_utf8_lossy(content)));
    }
}

fn file(name: &str) -> String {
    format!("/_packages/raw/{name}/1.0.0/file.txt")
}

/// `first` and `second`, with `first` knowing `app` 1.0.0 as a version that
/// uses the blob `old`: its first delete reads every stored version.
async fn first_has_read_app(root: &Path) -> (Module, Module) {
    let core = fake_core().await;
    let (first, second) = (
        Module::start(root, "first", &core),
        Module::start(root, "second", &core),
    );
    first.publish("app", b"old").await;
    first.publish("scratch", b"scratch").await;
    first.delete("scratch").await;
    (first, second)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_keeps_the_file_of_a_version_another_process_republished() {
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = first_has_read_app(dir.path()).await;

    second.delete("app").await;
    second.publish("app", b"new").await;
    first.publish("copy", b"new").await;
    first.delete("copy").await;

    second.assert_serves("app", b"new").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_keeps_the_file_of_a_version_republished_after_another_process_deleted_it() {
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = first_has_read_app(dir.path()).await;

    second.delete("app").await;
    first.publish("app", b"new").await;
    first.publish("copy", b"new").await;
    first.delete("copy").await;

    first.assert_serves("app", b"new").await;
}

/// A process killed with no chance to clean up holds nothing the next one, or
/// one still running, has to wait for.
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_process_leaves_the_others_free_to_delete() {
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = first_has_read_app(dir.path()).await;
    second.publish("copy", b"old").await;
    drop(second);

    first.delete("app").await;
    first.assert_serves("copy", b"old").await;
    first.delete("copy").await;
    let stored = std::fs::read_dir(dir.path().join("shared/artifacts/blobs")).unwrap();
    // Beside each object the files engine keeps its lock and revision.
    let blobs = stored.filter(|entry| entry.as_ref().unwrap().file_name().len() == 64);
    assert_eq!(blobs.count(), 0);
}
