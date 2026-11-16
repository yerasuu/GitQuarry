use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::post;
use gitquarry_artifacts::config::Limits;
use gitquarry_artifacts::core_client::CoreClient;
use gitquarry_artifacts::state::ArtifactsState;
use gitquarry_artifacts::web::router;
use gitquarry_wire::artifacts::{CALLER_HEADER, NamespacePermissionRequest, OWNER_HEADER, PermissionLevel};
use gitquarry_wire::ipc::INTERNAL_TOKEN_HEADER;
use gitquarry_wire::{WIRE_PROTOCOL_VERSION, WIRE_VERSION_HEADER};
use s3db::{LocalBackend, LocalEngine, LocalParams};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tower::ServiceExt;

const TOKEN: &str = "internal secret";
const MAX_BLOB_BYTES: u64 = 64;
const LIMITS: Limits = Limits {
    max_blob_bytes: MAX_BLOB_BYTES,
    quota_bytes: 1 << 20,
};

fn alice_ns() -> String {
    format!("user:{}", "a".repeat(32))
}

fn acme_ns() -> String {
    format!("group:{}", "b".repeat(32))
}

fn rank(level: PermissionLevel) -> u8 {
    match level {
        PermissionLevel::Guest => 1,
        PermissionLevel::Reporter => 2,
        PermissionLevel::Developer => 3,
        PermissionLevel::Maintainer => 4,
        PermissionLevel::Owner => 5,
    }
}

/// Core's decisions for these tests: alice owns her user namespace and is a
/// developer in acme; reader can only read alice's namespace; anyone else
/// holds nothing.
async fn handler_namespace_permission(
    headers: HeaderMap,
    body: axum::Json<NamespacePermissionRequest>,
) -> impl IntoResponse {
    if headers.get(INTERNAL_TOKEN_HEADER).and_then(|v| v.to_str().ok()) != Some(TOKEN) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let request = body.0;
    let owner = request.owner.to_string();
    let held = match (request.username.as_str(), owner) {
        ("alice", o) if o == alice_ns() => 5,
        ("alice", o) if o == acme_ns() => 3,
        ("reader", o) if o == alice_ns() => 2,
        _ => 0,
    };
    axum::Json(serde_json::json!({ "ok": held >= rank(request.require) })).into_response()
}

async fn fake_core() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/_internal/artifacts/namespace-permission",
        post(handler_namespace_permission),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/_internal")
}

struct Env {
    app: Router,
    _dir: tempfile::TempDir,
}

async fn env_with(limits: Limits, core_url: String) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let backend = LocalBackend::new(&LocalParams {
        bucket: dir.path().to_string_lossy().to_string(),
        engine: LocalEngine::Redb,
    });
    let cipher = s3db_crypto::Cipher::derive("test passphrase", &[101u8; s3db_crypto::SALT_LEN]).unwrap();
    let state = Arc::new(ArtifactsState {
        backend: Arc::new(backend),
        cipher: Arc::new(cipher),
        core: CoreClient::new(core_url, TOKEN.to_string()).unwrap(),
        limits,
        internal_token: TOKEN.to_string(),
    });
    Env {
        app: router(state),
        _dir: dir,
    }
}

async fn env() -> Env {
    env_with(LIMITS, fake_core().await).await
}

/// A request as core's proxy forwards it: signed, with the caller (if any)
/// and the namespace core resolved.
fn forwarded(method: Method, uri: &str, user: Option<&str>, owner: &str) -> axum::http::request::Builder {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(INTERNAL_TOKEN_HEADER, TOKEN)
        .header(WIRE_VERSION_HEADER, WIRE_PROTOCOL_VERSION)
        .header(OWNER_HEADER, owner);
    match user {
        Some(user) => builder.header(CALLER_HEADER, user),
        None => builder,
    }
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Answer {
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    fn code(&self) -> String {
        let json = self.json();
        assert!(json.get("message").is_some_and(|m| m.is_string()), "{json}");
        assert!(json.get("hint").is_some(), "{json}");
        json["code"].as_str().unwrap().to_string()
    }
}

async fn send(env: &Env, request: Request<Body>) -> Answer {
    let response = env.app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Answer { status, headers, body }
}

async fn put_raw(env: &Env, uri: &str, user: &str, owner: &str, bytes: &[u8]) -> Answer {
    let request = forwarded(Method::PUT, uri, Some(user), owner)
        .body(Body::from(bytes.to_vec()))
        .unwrap();
    send(env, request).await
}

async fn get_as(env: &Env, method: Method, uri: &str, user: Option<&str>, owner: &str) -> Answer {
    send(env, forwarded(method, uri, user, owner).body(Body::empty()).unwrap()).await
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

const TOOL: &str = "/_packages/raw/tool/1.0.0/tool.tgz";

#[tokio::test]
async fn health_needs_the_internal_token() {
    let env = env().await;
    let without = Request::get("/_internal/health").body(Body::empty()).unwrap();
    assert_eq!(send(&env, without).await.status, StatusCode::UNAUTHORIZED);
    let with = forwarded(Method::GET, "/_internal/health", None, &alice_ns())
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&env, with).await.status, StatusCode::OK);
}

#[tokio::test]
async fn raw_publish_then_download_round_trips() {
    let env = env().await;
    let published = put_raw(&env, TOOL, "alice", &alice_ns(), b"tool bytes").await;
    assert_eq!(published.status, StatusCode::CREATED);
    assert_eq!(published.json()["sha256"], sha256_hex(b"tool bytes"));
    assert_eq!(published.json()["size"], 10);

    let downloaded = get_as(&env, Method::GET, TOOL, Some("reader"), &alice_ns()).await;
    assert_eq!(downloaded.status, StatusCode::OK);
    assert_eq!(&downloaded.body[..], b"tool bytes");
    assert_eq!(downloaded.headers[header::CONTENT_TYPE], "application/gzip");
    assert_eq!(downloaded.headers[header::CONTENT_LENGTH], "10");
    assert_eq!(
        downloaded.headers[header::CONTENT_DISPOSITION],
        "attachment; filename=\"tool.tgz\""
    );
    assert_eq!(downloaded.headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");

    let head = get_as(&env, Method::HEAD, TOOL, Some("reader"), &alice_ns()).await;
    assert_eq!(head.status, StatusCode::OK);
    assert_eq!(head.headers[header::CONTENT_LENGTH], "10");
    assert!(head.body.is_empty());
}

#[tokio::test]
async fn uploaded_html_is_served_as_an_opaque_attachment() {
    let env = env().await;
    let uri = "/_packages/raw/site/1.0.0/index.html";
    let html = b"<script>alert(document.cookie)</script>";
    assert_eq!(
        put_raw(&env, uri, "alice", &alice_ns(), html).await.status,
        StatusCode::CREATED
    );

    let downloaded = get_as(&env, Method::GET, uri, Some("alice"), &alice_ns()).await;
    assert_eq!(downloaded.status, StatusCode::OK);
    assert_eq!(downloaded.headers[header::CONTENT_TYPE], "application/octet-stream");
    assert_eq!(downloaded.headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert!(
        downloaded.headers[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("attachment;")
    );
}

#[tokio::test]
async fn republishing_a_version_is_409_but_a_new_version_of_the_same_bytes_is_not() {
    let env = env().await;
    assert_eq!(
        put_raw(&env, TOOL, "alice", &alice_ns(), b"same").await.status,
        StatusCode::CREATED
    );

    let again = put_raw(&env, TOOL, "alice", &alice_ns(), b"same").await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    assert_eq!(again.code(), "version_exists");

    let next = put_raw(
        &env,
        "/_packages/raw/tool/1.0.1/tool.tgz",
        "alice",
        &alice_ns(),
        b"same",
    )
    .await;
    assert_eq!(next.status, StatusCode::CREATED);
}

#[tokio::test]
async fn identity_headers_without_the_internal_token_are_refused() {
    let env = env().await;
    assert_eq!(
        put_raw(&env, TOOL, "alice", &alice_ns(), b"x").await.status,
        StatusCode::CREATED
    );

    for method in [Method::GET, Method::PUT] {
        let request = Request::builder()
            .method(method)
            .uri(TOOL)
            .header(WIRE_VERSION_HEADER, WIRE_PROTOCOL_VERSION)
            .header(CALLER_HEADER, "alice")
            .header(OWNER_HEADER, alice_ns())
            .header(INTERNAL_TOKEN_HEADER, "guessed")
            .body(Body::from("y"))
            .unwrap();
        assert_eq!(send(&env, request).await.status, StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn an_anonymous_caller_is_401() {
    let env = env().await;
    let answer = get_as(&env, Method::GET, TOOL, None, &alice_ns()).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert_eq!(answer.code(), "unauthenticated");
    assert!(answer.headers.contains_key(header::WWW_AUTHENTICATE));
}

#[tokio::test]
async fn a_caller_without_the_tier_is_403() {
    let env = env().await;
    let stranger = put_raw(&env, TOOL, "mallory", &alice_ns(), b"x").await;
    assert_eq!(stranger.status, StatusCode::FORBIDDEN);
    assert_eq!(stranger.code(), "forbidden");
    let reader = put_raw(&env, TOOL, "reader", &alice_ns(), b"x").await;
    assert_eq!(reader.status, StatusCode::FORBIDDEN);

    assert_eq!(
        put_raw(&env, TOOL, "alice", &alice_ns(), b"x").await.status,
        StatusCode::CREATED
    );
    let download = get_as(&env, Method::GET, TOOL, Some("mallory"), &alice_ns()).await;
    assert_eq!(download.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_missing_package_version_or_file_is_404() {
    let env = env().await;
    assert_eq!(
        put_raw(&env, TOOL, "alice", &alice_ns(), b"x").await.status,
        StatusCode::CREATED
    );
    for uri in [
        "/_packages/raw/nothing/1.0.0/tool.tgz",
        "/_packages/raw/tool/9.9.9/tool.tgz",
        "/_packages/raw/tool/1.0.0/other.tgz",
    ] {
        let answer = get_as(&env, Method::GET, uri, Some("alice"), &alice_ns()).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(answer.code(), "not_found");
    }
}

#[tokio::test]
async fn another_namespaces_package_is_404_to_read_and_409_to_publish() {
    let env = env().await;
    assert_eq!(
        put_raw(&env, TOOL, "alice", &acme_ns(), b"acme").await.status,
        StatusCode::CREATED
    );

    let read = get_as(&env, Method::GET, TOOL, Some("alice"), &alice_ns()).await;
    assert_eq!(read.status, StatusCode::NOT_FOUND);
    let publish = put_raw(
        &env,
        "/_packages/raw/tool/2.0.0/tool.tgz",
        "alice",
        &alice_ns(),
        b"mine",
    )
    .await;
    assert_eq!(publish.status, StatusCode::CONFLICT);
    assert_eq!(publish.code(), "package_name_taken");
}

#[tokio::test]
async fn a_body_over_max_blob_bytes_is_413() {
    let env = env().await;
    let too_big = vec![7u8; MAX_BLOB_BYTES as usize + 1];
    let answer = put_raw(&env, TOOL, "alice", &alice_ns(), &too_big).await;
    assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(answer.code(), "request_too_large");

    let exact = vec![7u8; MAX_BLOB_BYTES as usize];
    assert_eq!(
        put_raw(&env, TOOL, "alice", &alice_ns(), &exact).await.status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn a_publish_past_the_quota_is_413() {
    let limits = Limits {
        max_blob_bytes: MAX_BLOB_BYTES,
        quota_bytes: 10,
    };
    let env = env_with(limits, fake_core().await).await;
    assert_eq!(
        put_raw(&env, TOOL, "alice", &alice_ns(), b"12345678").await.status,
        StatusCode::CREATED
    );
    let answer = put_raw(
        &env,
        "/_packages/raw/tool/2.0.0/tool.tgz",
        "alice",
        &alice_ns(),
        b"abcdefgh",
    )
    .await;
    assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(answer.code(), "quota_exceeded");
}

#[tokio::test]
async fn bad_names_are_400_before_any_key_is_formed() {
    let env = env().await;
    for uri in [
        "/_packages/raw/%2e%2e%2fx/1.0.0/tool.tgz",
        "/_packages/raw/a%2fb/1.0.0/tool.tgz",
        "/_packages/raw/meta/1.0.0/tool.tgz",
        "/_packages/raw/tool/..%2f1/tool.tgz",
        "/_packages/raw/tool/1.0.0/%2e%2e",
        "/_packages/raw/tool/1.0.0/a%22b",
    ] {
        let answer = put_raw(&env, uri, "alice", &alice_ns(), b"x").await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(answer.code(), "invalid_parameter");
    }
    let no_owner = Request::put(TOOL)
        .header(INTERNAL_TOKEN_HEADER, TOKEN)
        .header(WIRE_VERSION_HEADER, WIRE_PROTOCOL_VERSION)
        .header(CALLER_HEADER, "alice")
        .body(Body::from("x"))
        .unwrap();
    assert_eq!(send(&env, no_owner).await.status, StatusCode::BAD_REQUEST);
    let bad_owner = put_raw(&env, TOOL, "alice", "user:../x", b"x").await;
    assert_eq!(bad_owner.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_body_that_does_not_match_its_declared_sha256_is_400() {
    let env = env().await;
    let request = forwarded(Method::PUT, TOOL, Some("alice"), &alice_ns())
        .header("x-checksum-sha256", sha256_hex(b"other"))
        .body(Body::from("actual"))
        .unwrap();
    let answer = send(&env, request).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(answer.code(), "integrity_mismatch");

    let request = forwarded(Method::PUT, TOOL, Some("alice"), &alice_ns())
        .header("x-checksum-sha256", sha256_hex(b"actual"))
        .body(Body::from("actual"))
        .unwrap();
    assert_eq!(send(&env, request).await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn core_unreachable_is_502() {
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = closed.local_addr().unwrap();
    drop(closed);
    let env = env_with(LIMITS, format!("http://{addr}/_internal")).await;
    let answer = put_raw(&env, TOOL, "alice", &alice_ns(), b"x").await;
    assert_eq!(answer.status, StatusCode::BAD_GATEWAY);
    assert_eq!(answer.code(), "core_unavailable");
}
