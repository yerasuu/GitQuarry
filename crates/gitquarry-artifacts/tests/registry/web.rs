use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::post;
use gitquarry_artifacts::config::Limits;
use gitquarry_artifacts::core_client::CoreClient;
use gitquarry_artifacts::state::ArtifactsState;
use gitquarry_artifacts::storage::reclaim::Removals;
use gitquarry_artifacts::web::router;
use gitquarry_wire::artifacts::{
    CALLER_HEADER, CALLER_UID_HEADER, NAMESPACE_HEADER, NamespaceOwner, NamespacePermissionRequest, OWNER_HEADER,
    PermissionLevel,
};
use gitquarry_wire::ipc::{AcceptedTokens, INTERNAL_TOKEN_HEADER};
use gitquarry_wire::{WIRE_PROTOCOL_VERSION, WIRE_VERSION_HEADER};
use s3db::{LocalBackend, LocalEngine, LocalParams};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

const TOKEN: &str = "internal secret";
const MAX_BLOB_BYTES: u64 = 64;
const LIMITS: Limits = Limits {
    max_blob_bytes: MAX_BLOB_BYTES,
    quota_bytes: 1 << 20,
    max_versions_per_package: 1000,
    max_packument_bytes: 64 << 20,
    max_concurrent_downloads: 16,
    max_concurrent_publishes: 4,
    download_idle_timeout_secs: 60,
};

fn alice_ns() -> String {
    format!("user:{}", "a".repeat(32))
}

fn acme_ns() -> String {
    format!("group:{}", "b".repeat(32))
}

fn bob_ns() -> String {
    format!("user:{}", "c".repeat(32))
}

/// The group `acme/sub`.
fn acme_sub_ns() -> String {
    format!("group:{}", "d".repeat(32))
}

/// The [`NAMESPACE_HEADER`] core's proxy sends with each owner above.
fn namespace_name(owner: &str) -> &'static str {
    match owner {
        o if o == alice_ns() => "alice",
        o if o == acme_ns() => "acme",
        o if o == bob_ns() => "bob",
        o if o == acme_sub_ns() => "acme%2Fsub",
        _ => "other",
    }
}

/// The account the tests send `user` as.
fn uid_of(user: &str) -> String {
    sha256_hex(user.as_bytes())[..32].to_string()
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
/// developer in acme and acme/sub; bob owns his; reader can only read
/// alice's namespace; anyone else holds nothing.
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
        ("alice", o) if o == acme_ns() || o == acme_sub_ns() => 3,
        ("bob", o) if o == bob_ns() => 5,
        ("reader", o) if o == alice_ns() => 2,
        _ => 0,
    };
    axum::Json(serde_json::json!({ "ok": held >= rank(request.require) })).into_response()
}

async fn fake_core() -> String {
    core_answering(post(handler_namespace_permission)).await
}

async fn core_answering(namespace_permission: axum::routing::MethodRouter) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route("/_internal/artifacts/namespace-permission", namespace_permission);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/_internal")
}

struct Env {
    app: Router,
    state: Arc<ArtifactsState>,
    _dir: tempfile::TempDir,
}

async fn env_with(limits: Limits, core_url: String) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let backend = LocalBackend::new(&LocalParams::new(dir.path().to_string_lossy(), LocalEngine::Redb));
    let cipher = s3db_crypto::Cipher::derive("test passphrase", &[101u8; s3db_crypto::SALT_LEN]).unwrap();
    let state = Arc::new(ArtifactsState::new(
        Arc::new(backend),
        Arc::new(cipher),
        CoreClient::new(core_url, TOKEN.to_string()).unwrap(),
        limits,
        AcceptedTokens::new(TOKEN.to_string(), None),
    ));
    Env {
        app: router(Arc::clone(&state)),
        state,
        _dir: dir,
    }
}

async fn env() -> Env {
    env_with(LIMITS, fake_core().await).await
}

/// A request as core's proxy forwards it: signed, with the caller (if any),
/// the namespace core resolved and its name.
fn forwarded(method: Method, uri: &str, user: Option<&str>, owner: &str) -> axum::http::request::Builder {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(INTERNAL_TOKEN_HEADER, TOKEN)
        .header(WIRE_VERSION_HEADER, WIRE_PROTOCOL_VERSION)
        .header(OWNER_HEADER, owner)
        .header(NAMESPACE_HEADER, namespace_name(owner));
    match user {
        Some(user) => builder
            .header(CALLER_HEADER, user)
            .header(CALLER_UID_HEADER, uid_of(user)),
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

async fn read_answer(response: axum::response::Response) -> Answer {
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Answer { status, headers, body }
}

async fn send(env: &Env, request: Request<Body>) -> Answer {
    read_answer(env.app.clone().oneshot(request).await.unwrap()).await
}

fn assert_busy(answer: &Answer) {
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.code(), "busy");
    assert_eq!(answer.headers[header::RETRY_AFTER], "2");
}

/// A request body that sends `first`, then waits for the test to send the
/// rest through the returned channel and to drop it. The second chunk only
/// fits in the channel once the server has taken the first, which is how a
/// test knows the handler is past its publish slot and reading.
async fn slow_body(first: &'static [u8]) -> (tokio::sync::mpsc::Sender<Bytes>, Body) {
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(1);
    tx.send(Bytes::from_static(first)).await.unwrap();
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|chunk| (Ok::<_, std::convert::Infallible>(chunk), rx))
    });
    (tx, Body::from_stream(stream))
}

/// A publish whose body is still arriving, so it holds a publish slot until
/// `tx` sends `rest` and is dropped, or its task is aborted.
struct SlowPublish {
    tx: tokio::sync::mpsc::Sender<Bytes>,
    task: tokio::task::JoinHandle<Answer>,
}

impl SlowPublish {
    /// Returns once the server has started reading the body.
    async fn start(
        env: &Env,
        request: axum::http::request::Builder,
        first: &'static [u8],
        second: &'static [u8],
    ) -> Self {
        let (tx, body) = slow_body(first).await;
        let app = env.app.clone();
        let request = request.body(body).unwrap();
        let task = tokio::spawn(async move { read_answer(app.oneshot(request).await.unwrap()).await });
        tx.send(Bytes::from_static(second)).await.unwrap();
        SlowPublish { tx, task }
    }

    async fn finish(self, rest: &'static [u8]) -> Answer {
        self.tx.send(Bytes::from_static(rest)).await.unwrap();
        drop(self.tx);
        self.task.await.unwrap()
    }

    /// What hyper does to a handler whose client hangs up.
    async fn abandon(self) {
        self.task.abort();
        assert!(self.task.await.is_err_and(|e| e.is_cancelled()));
    }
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

/// Core lets alice publish until a blob of the package is in the bucket.
#[tokio::test]
async fn a_publish_is_refused_when_its_caller_loses_the_namespace_while_its_blobs_are_stored() {
    let bucket = Arc::new(std::sync::OnceLock::<Arc<ArtifactsState>>::new());
    let stored = Arc::clone(&bucket);
    let core = core_answering(post(move || {
        let stored = Arc::clone(&stored);
        async move {
            let state = stored.get().unwrap();
            let keys = s3db::list_all_keys(state.backend.as_ref(), "").await.unwrap();
            let ok = !keys.iter().any(|key| key.contains("/blobs/"));
            axum::Json(serde_json::json!({ "ok": ok }))
        }
    }))
    .await;
    let env = env_with(LIMITS, core).await;
    assert!(bucket.set(Arc::clone(&env.state)).is_ok());

    let published = put_raw(&env, TOOL, "alice", &alice_ns(), b"tool bytes").await;

    assert_eq!(published.status, StatusCode::FORBIDDEN, "{:?}", published.body);
    assert_eq!(published.code(), "forbidden");
    let keys = s3db::list_all_keys(env.state.backend.as_ref(), "").await.unwrap();
    assert!(
        !keys.iter().any(|key| key.contains("1.0.0")),
        "published all the same: {keys:?}"
    );
}

/// By the name alone core would decide for whoever has taken it since, so each
/// question, the ones after a publish's body included, is about the account.
#[tokio::test]
async fn core_is_always_asked_about_the_account_and_not_only_its_name() {
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&asked);
    let core = core_answering(post(move |body: axum::Json<serde_json::Value>| async move {
        seen.lock().unwrap().push(body.0["user_uid"].clone());
        axum::Json(serde_json::json!({ "ok": true }))
    }))
    .await;
    let env = env_with(LIMITS, core).await;
    let delete = "/_internal/packages/raw/tool/versions/1.0.0";

    let published = put_raw(&env, TOOL, "alice", &alice_ns(), b"tool bytes").await;
    assert_eq!(published.status, StatusCode::CREATED);
    assert_eq!(asked.lock().unwrap().len(), 3);
    for (method, uri) in [(Method::GET, TOOL), (Method::DELETE, delete)] {
        let answer = get_as(&env, method, uri, Some("alice"), &alice_ns()).await;
        assert_eq!(answer.status, StatusCode::OK, "{uri}");
    }

    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 5);
    assert!(asked.iter().all(|uid| uid == uid_of("alice").as_str()), "{asked:?}");
}

#[tokio::test]
async fn a_caller_without_a_usable_account_uid_is_a_400() {
    let env = env().await;
    for uid in [None, Some(&b""[..]), Some(b"../x"), Some(b"\xff")] {
        for method in [Method::GET, Method::PUT] {
            let mut request = forwarded(method, TOOL, None, &alice_ns()).header(CALLER_HEADER, "alice");
            if let Some(uid) = uid {
                request = request.header(CALLER_UID_HEADER, uid);
            }
            let answer = send(&env, request.body(Body::from("x")).unwrap()).await;
            assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{uid:?}");
            assert_eq!(answer.code(), "invalid_parameter");
        }
    }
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

/// What a restore from a backup that lost the blobs leaves behind.
#[tokio::test]
async fn a_file_whose_blob_is_gone_is_a_404_that_says_so_until_it_is_published_again() {
    let env = env().await;
    put_raw(&env, TOOL, "alice", &alice_ns(), b"tool bytes").await;
    let blob_key = format!("artifacts/blobs/{}", sha256_hex(b"tool bytes"));
    let _ = env.state.backend.delete(&blob_key).await.unwrap();

    let answer = get_as(&env, Method::GET, TOOL, Some("alice"), &alice_ns()).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(answer.code(), "not_found");
    let json = answer.json();
    assert!(json["message"].as_str().unwrap().contains("missing from"), "{json}");
    assert!(json["hint"].as_str().unwrap().contains("backup"), "{json}");
    assert!(!json.to_string().contains("artifacts/blobs"), "{json}");
    let head = get_as(&env, Method::HEAD, TOOL, Some("alice"), &alice_ns()).await;
    assert_eq!(
        head.status,
        StatusCode::NOT_FOUND,
        "a HEAD must answer what a GET would"
    );

    let again = "/_packages/raw/tool/1.0.1/tool.tgz";
    put_raw(&env, again, "alice", &alice_ns(), b"tool bytes").await;
    for method in [Method::GET, Method::HEAD] {
        let answer = get_as(&env, method, TOOL, Some("alice"), &alice_ns()).await;
        assert_eq!(answer.status, StatusCode::OK);
    }
}

#[tokio::test]
async fn a_scoped_npm_name_with_an_unencoded_slash_is_a_json_404_that_names_the_encoding() {
    let env = env().await;
    for uri in ["/_packages/npm/@alice/x", "/_packages/npm/@alice/x/-/x-1.0.0.tgz"] {
        let answer = get_as(&env, Method::GET, uri, Some("alice"), &alice_ns()).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(answer.code(), "not_found");
        assert_eq!(answer.headers[header::CONTENT_TYPE], "application/json");
        assert!(answer.json()["hint"].as_str().unwrap().contains("@scope%2Fname"));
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
        // One raw version, its 8 bytes and a record of a little over 200,
        // fits; a second doesn't.
        quota_bytes: 400,
        max_versions_per_package: 1000,
        max_packument_bytes: 64 << 20,
        max_concurrent_downloads: 16,
        max_concurrent_publishes: 4,
        download_idle_timeout_secs: 60,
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
        .header(CALLER_UID_HEADER, uid_of("alice"))
        .body(Body::from("x"))
        .unwrap();
    assert_eq!(send(&env, no_owner).await.status, StatusCode::BAD_REQUEST);
    let bad_owner = put_raw(&env, TOOL, "alice", "user:../x", b"x").await;
    assert_eq!(bad_owner.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_publish_without_the_namespace_name_is_400_but_a_read_is_not() {
    let env = env().await;
    assert_eq!(
        put_raw(&env, TOOL, "alice", &alice_ns(), b"x").await.status,
        StatusCode::CREATED
    );
    let mut publish = forwarded(
        Method::PUT,
        "/_packages/raw/tool/2.0.0/tool.tgz",
        Some("alice"),
        &alice_ns(),
    )
    .body(Body::from("y"))
    .unwrap();
    publish.headers_mut().remove(NAMESPACE_HEADER);
    let answer = send(&env, publish).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(answer.code(), "invalid_parameter");

    let mut read = forwarded(Method::GET, TOOL, Some("alice"), &alice_ns())
        .body(Body::empty())
        .unwrap();
    read.headers_mut().remove(NAMESPACE_HEADER);
    assert_eq!(send(&env, read).await.status, StatusCode::OK);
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
    // Port 1 is outside the ephemeral range, so no parallel test's fake core can bind it and the connect is refused.
    let env = env_with(LIMITS, "http://127.0.0.1:1/_internal".to_string()).await;
    let answer = put_raw(&env, TOOL, "alice", &alice_ns(), b"x").await;
    assert_eq!(answer.status, StatusCode::BAD_GATEWAY);
    assert_eq!(answer.code(), "core_unavailable");
}

#[tokio::test]
async fn a_download_past_the_limit_is_503_until_one_finishes_or_its_client_drops() {
    let limits = Limits {
        max_blob_bytes: 1 << 20,
        max_concurrent_downloads: 2,
        ..LIMITS
    };
    let env = env_with(limits, fake_core().await).await;
    // Several frames' worth, so a body can be dropped part-way through.
    let content: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
    assert_eq!(
        put_raw(&env, TOOL, "alice", &alice_ns(), &content).await.status,
        StatusCode::CREATED
    );
    let open = || async {
        let request = forwarded(Method::GET, TOOL, Some("reader"), &alice_ns())
            .body(Body::empty())
            .unwrap();
        let response = env.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response
    };

    let first = open().await;
    let second = open().await;
    assert_busy(&get_as(&env, Method::GET, TOOL, Some("reader"), &alice_ns()).await);
    assert_eq!(
        get_as(&env, Method::HEAD, TOOL, Some("reader"), &alice_ns())
            .await
            .status,
        StatusCode::OK,
        "a HEAD fetches no blob and takes no slot"
    );

    let mut partial = first.into_body().into_data_stream();
    assert!(
        !futures::StreamExt::next(&mut partial)
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    drop(partial);
    let whole = get_as(&env, Method::GET, TOOL, Some("reader"), &alice_ns()).await;
    assert_eq!(whole.status, StatusCode::OK);
    assert_eq!(&whole.body[..], &content[..]);

    let rest = axum::body::to_bytes(second.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&rest[..], &content[..]);
    let _third = open().await;
    let _fourth = open().await;
    assert_busy(&get_as(&env, Method::GET, TOOL, Some("reader"), &alice_ns()).await);
}

#[tokio::test]
async fn a_download_nobody_reads_loses_its_slot_and_ends_in_an_error() {
    let limits = Limits {
        max_blob_bytes: 1 << 20,
        max_concurrent_downloads: 1,
        download_idle_timeout_secs: 1,
        ..LIMITS
    };
    let env = env_with(limits, fake_core().await).await;
    let content: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
    assert_eq!(
        put_raw(&env, TOOL, "alice", &alice_ns(), &content).await.status,
        StatusCode::CREATED
    );
    let request = forwarded(Method::GET, TOOL, Some("reader"), &alice_ns())
        .body(Body::empty())
        .unwrap();
    let stalled = env.app.clone().oneshot(request).await.unwrap();
    assert_eq!(stalled.status(), StatusCode::OK);
    assert_busy(&get_as(&env, Method::GET, TOOL, Some("reader"), &alice_ns()).await);

    // `stalled` is kept and never polled, as hyper does with a client that has
    // stopped reading.
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let whole = get_as(&env, Method::GET, TOOL, Some("reader"), &alice_ns()).await;
    assert_eq!(whole.status, StatusCode::OK);
    assert_eq!(&whole.body[..], &content[..]);

    let cut = axum::body::to_bytes(stalled.into_body(), usize::MAX).await;
    assert!(cut.is_err(), "a download cut for idling must not look complete");
}

#[tokio::test]
async fn a_slow_download_that_keeps_reading_is_not_cut() {
    let limits = Limits {
        max_blob_bytes: 1 << 20,
        max_concurrent_downloads: 1,
        download_idle_timeout_secs: 1,
        ..LIMITS
    };
    let env = env_with(limits, fake_core().await).await;
    let content: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();
    assert_eq!(
        put_raw(&env, TOOL, "alice", &alice_ns(), &content).await.status,
        StatusCode::CREATED
    );
    let request = forwarded(Method::GET, TOOL, Some("reader"), &alice_ns())
        .body(Body::empty())
        .unwrap();
    let response = env.app.clone().oneshot(request).await.unwrap();
    let mut stream = response.into_body().into_data_stream();
    let mut read = Vec::new();
    let started = std::time::Instant::now();
    while let Some(chunk) = futures::StreamExt::next(&mut stream).await {
        read.extend_from_slice(&chunk.unwrap());
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }
    assert!(
        started.elapsed() > std::time::Duration::from_secs(1),
        "the transfer outlasted the limit"
    );
    assert_eq!(read, content);
}

mod npm {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use gitquarry_wire::artifacts::NPM_REGISTRY_URL_HEADER;
    use serde_json::{Value, json};
    use sha1::Sha1;
    use sha2::Sha512;

    const WIDGET: &str = "/_packages/npm/@acme%2fwidget";
    const REGISTRY: &str = "https://git.example/_packages/acme/npm/";

    fn shasum(bytes: &[u8]) -> String {
        Sha1::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn integrity(bytes: &[u8]) -> String {
        format!("sha512-{}", STANDARD.encode(Sha512::digest(bytes)))
    }

    /// What `npm publish` sends.
    fn publish_body(name: &str, version: &str, tag: &str, tarball: &[u8]) -> Value {
        json!({
            "_id": name,
            "name": name,
            "dist-tags": { tag: version },
            "versions": {
                version: {
                    "name": name,
                    "version": version,
                    "dist": {
                        "shasum": shasum(tarball),
                        "integrity": integrity(tarball),
                        "tarball": "http://localhost/ignored.tgz",
                    },
                },
            },
            "access": null,
            "_attachments": {
                format!("{name}-{version}.tgz"): {
                    "content_type": "application/octet-stream",
                    "data": STANDARD.encode(tarball),
                    "length": tarball.len(),
                },
            },
        })
    }

    async fn publish(env: &Env, uri: &str, user: &str, owner: &str, body: &Value) -> Answer {
        let request = forwarded(Method::PUT, uri, Some(user), owner)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap();
        send(env, request).await
    }

    async fn packument(env: &Env, uri: &str, user: Option<&str>, owner: &str) -> Answer {
        let request = forwarded(Method::GET, uri, user, owner)
            .header(NPM_REGISTRY_URL_HEADER, REGISTRY)
            .body(Body::empty())
            .unwrap();
        send(env, request).await
    }

    #[tokio::test]
    async fn publish_then_install_round_trips_a_scoped_package() {
        let env = env().await;
        let tarball = b"widget tarball";
        let published = publish(
            &env,
            WIDGET,
            "alice",
            &acme_ns(),
            &publish_body("@acme/widget", "1.0.0", "latest", tarball),
        )
        .await;
        assert_eq!(published.status, StatusCode::CREATED, "{:?}", published.body);

        let doc = packument(&env, WIDGET, Some("alice"), &acme_ns()).await;
        assert_eq!(doc.status, StatusCode::OK);
        let doc = doc.json();
        assert_eq!(doc["name"], "@acme/widget");
        assert_eq!(doc["dist-tags"]["latest"], "1.0.0");
        let dist = &doc["versions"]["1.0.0"]["dist"];
        assert_eq!(
            dist["tarball"],
            "https://git.example/_packages/acme/npm/@acme%2fwidget/-/widget-1.0.0.tgz"
        );
        assert_eq!(dist["shasum"], shasum(tarball));
        assert_eq!(dist["integrity"], integrity(tarball));

        let uri = format!("{WIDGET}/-/widget-1.0.0.tgz");
        let downloaded = get_as(&env, Method::GET, &uri, Some("alice"), &acme_ns()).await;
        assert_eq!(downloaded.status, StatusCode::OK);
        assert_eq!(&downloaded.body[..], tarball);
        assert_eq!(downloaded.headers[header::CONTENT_TYPE], "application/gzip");
        assert_eq!(downloaded.headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(
            downloaded.headers[header::CONTENT_DISPOSITION],
            "attachment; filename=\"widget-1.0.0.tgz\""
        );
        let head = get_as(&env, Method::HEAD, &uri, Some("alice"), &acme_ns()).await;
        assert_eq!(head.status, StatusCode::OK);
        assert!(head.body.is_empty());
    }

    #[tokio::test]
    async fn republishing_a_version_is_409_and_a_tagged_publish_keeps_latest() {
        let env = env().await;
        let body = publish_body("left-pad", "1.0.0", "latest", b"v1");
        let uri = "/_packages/npm/left-pad";
        assert_eq!(
            publish(&env, uri, "alice", &alice_ns(), &body).await.status,
            StatusCode::CREATED
        );
        let again = publish(&env, uri, "alice", &alice_ns(), &body).await;
        assert_eq!(again.status, StatusCode::CONFLICT);
        assert_eq!(again.code(), "version_exists");

        let beta = publish_body("left-pad", "1.1.0-beta.1", "beta", b"v1");
        assert_eq!(
            publish(&env, uri, "alice", &alice_ns(), &beta).await.status,
            StatusCode::CREATED
        );
        let doc = packument(&env, uri, Some("reader"), &alice_ns()).await.json();
        assert_eq!(doc["dist-tags"], json!({ "latest": "1.0.0", "beta": "1.1.0-beta.1" }));
        assert_eq!(doc["versions"].as_object().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_declared_hash_that_does_not_match_the_tarball_is_400() {
        let env = env().await;
        let uri = "/_packages/npm/left-pad";
        let mut body = publish_body("left-pad", "1.0.0", "latest", b"real");
        body["versions"]["1.0.0"]["dist"]["shasum"] = json!(shasum(b"forged"));
        let answer = publish(&env, uri, "alice", &alice_ns(), &body).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
        assert_eq!(answer.code(), "integrity_mismatch");

        let mut body = publish_body("left-pad", "1.0.0", "latest", b"real");
        body["versions"]["1.0.0"]["dist"]["integrity"] = json!(integrity(b"forged"));
        assert_eq!(
            publish(&env, uri, "alice", &alice_ns(), &body).await.code(),
            "integrity_mismatch"
        );

        let mut body = publish_body("left-pad", "1.0.0", "latest", b"real");
        body["versions"]["1.0.0"]["dist"] = json!({});
        assert_eq!(
            publish(&env, uri, "alice", &alice_ns(), &body).await.code(),
            "invalid_parameter"
        );

        let doc = packument(&env, uri, Some("alice"), &alice_ns()).await;
        assert_eq!(doc.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn an_oversized_tarball_is_413_before_it_is_decoded() {
        let env = env().await;
        let uri = "/_packages/npm/left-pad";
        let big = vec![1u8; MAX_BLOB_BYTES as usize * 2];
        let answer = publish(
            &env,
            uri,
            "alice",
            &alice_ns(),
            &publish_body("left-pad", "1.0.0", "latest", &big),
        )
        .await;
        assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(answer.code(), "request_too_large");

        let just_over = vec![1u8; MAX_BLOB_BYTES as usize + 1];
        let body = publish_body("left-pad", "1.0.0", "latest", &just_over);
        assert_eq!(
            publish(&env, uri, "alice", &alice_ns(), &body).await.status,
            StatusCode::PAYLOAD_TOO_LARGE
        );

        let flood = forwarded(Method::PUT, uri, Some("alice"), &alice_ns())
            .body(Body::from(vec![b' '; 2 << 20]))
            .unwrap();
        let answer = send(&env, flood).await;
        assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(answer.code(), "request_too_large");
    }

    async fn publish_text(env: &Env, uri: &str, body: String) -> Answer {
        let request = forwarded(Method::PUT, uri, Some("alice"), &alice_ns())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        send(env, request).await
    }

    #[tokio::test]
    async fn an_attachment_with_escaped_slashes_decodes_to_the_same_tarball() {
        let env = env().await;
        let uri = "/_packages/npm/left-pad";
        // All ones encode to nothing but `/`, which a JSON encoder may escape.
        let tarball = [0xffu8; 30];
        let body = serde_json::to_string(&publish_body("left-pad", "1.0.0", "latest", &tarball)).unwrap();
        assert!(body.contains(&"/".repeat(40)));

        let published = publish_text(&env, uri, body.replace('/', "\\/")).await;
        assert_eq!(published.status, StatusCode::CREATED, "{:?}", published.body);
        let downloaded = get_as(
            &env,
            Method::GET,
            &format!("{uri}/-/left-pad-1.0.0.tgz"),
            Some("alice"),
            &alice_ns(),
        )
        .await;
        assert_eq!(&downloaded.body[..], &tarball[..]);
    }

    #[tokio::test]
    async fn a_second_or_repeated_attachment_or_bad_base64_is_400() {
        let env = env().await;
        let uri = "/_packages/npm/left-pad";
        let mut two = publish_body("left-pad", "1.0.0", "latest", b"x");
        two["_attachments"]["left-pad-1.0.1.tgz"] = json!({ "data": "eA==" });
        let answer = publish(&env, uri, "alice", &alice_ns(), &two).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
        assert_eq!(answer.code(), "invalid_parameter");

        let one = serde_json::to_string(&publish_body("left-pad", "1.0.0", "latest", b"x")).unwrap();
        let repeated = one.replacen(
            r#""_attachments":{"#,
            r#""_attachments":{"left-pad-1.0.0.tgz":{"data":"eQ=="},"#,
            1,
        );
        assert_ne!(repeated, one);
        let answer = publish_text(&env, uri, repeated).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
        assert_eq!(answer.code(), "invalid_parameter");

        let mut not_base64 = publish_body("left-pad", "1.0.0", "latest", b"x");
        not_base64["_attachments"]["left-pad-1.0.0.tgz"]["data"] = json!("e!==");
        let answer = publish(&env, uri, "alice", &alice_ns(), &not_base64).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
        assert_eq!(answer.code(), "invalid_parameter");

        assert!(env.state.backend.list_prefix("artifacts/").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_manifest_too_large_to_store_is_413_before_its_tarball_is_stored() {
        let env = env().await;
        let uri = "/_packages/npm/left-pad";
        let mut body = publish_body("left-pad", "1.0.0", "latest", b"tarball");
        body["versions"]["1.0.0"]["readme"] = json!("r".repeat(s3db::MAX_OBJECT_BYTES));

        let answer = publish(&env, uri, "alice", &alice_ns(), &body).await;

        assert_eq!(answer.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(answer.code(), "request_too_large");
        assert!(env.state.backend.list_prefix("artifacts/").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_version_past_the_cap_is_409_too_many_versions() {
        let limits = Limits {
            max_versions_per_package: 1,
            ..LIMITS
        };
        let env = env_with(limits, fake_core().await).await;
        let uri = "/_packages/npm/left-pad";
        let first = publish_body("left-pad", "1.0.0", "latest", b"v1");
        assert_eq!(
            publish(&env, uri, "alice", &alice_ns(), &first).await.status,
            StatusCode::CREATED
        );

        let second = publish_body("left-pad", "1.0.1", "latest", b"v2");
        let answer = publish(&env, uri, "alice", &alice_ns(), &second).await;

        assert_eq!(answer.status, StatusCode::CONFLICT);
        assert_eq!(answer.code(), "too_many_versions");
    }

    #[tokio::test]
    async fn bad_names_and_mismatched_bodies_are_400() {
        let env = env().await;
        for uri in [
            "/_packages/npm/Upper",
            "/_packages/npm/%2e%2e%2fx",
            "/_packages/npm/@a%2f..%2fb",
        ] {
            let answer = packument(&env, uri, Some("alice"), &alice_ns()).await;
            assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(answer.code(), "invalid_parameter");
        }
        let other_name = publish_body("right-pad", "1.0.0", "latest", b"x");
        let answer = publish(&env, "/_packages/npm/left-pad", "alice", &alice_ns(), &other_name).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
        let not_json = forwarded(Method::PUT, "/_packages/npm/left-pad", Some("alice"), &alice_ns())
            .body(Body::from("{"))
            .unwrap();
        assert_eq!(send(&env, not_json).await.status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn npm_routes_check_identity_permission_and_namespace() {
        let env = env().await;
        let uri = "/_packages/npm/left-pad";
        let body = publish_body("left-pad", "1.0.0", "latest", b"x");
        assert_eq!(
            publish(&env, uri, "reader", &alice_ns(), &body).await.status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            publish(&env, uri, "alice", &alice_ns(), &body).await.status,
            StatusCode::CREATED
        );

        assert_eq!(
            packument(&env, uri, None, &alice_ns()).await.status,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            packument(&env, uri, Some("mallory"), &alice_ns()).await.status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            packument(&env, uri, Some("alice"), &acme_ns()).await.status,
            StatusCode::NOT_FOUND
        );
        let missing = get_as(
            &env,
            Method::GET,
            "/_packages/npm/left-pad/-/left-pad-9.0.0.tgz",
            Some("alice"),
            &alice_ns(),
        )
        .await;
        assert_eq!(missing.status, StatusCode::NOT_FOUND);
        let unrelated = get_as(
            &env,
            Method::GET,
            "/_packages/npm/left-pad/-/other-1.0.0.tgz",
            Some("alice"),
            &alice_ns(),
        )
        .await;
        assert_eq!(unrelated.status, StatusCode::NOT_FOUND);
    }

    const LEFT_PAD: &str = "/_packages/npm/left-pad";

    /// A publish carrying the fields a real `npm publish` adds beyond the
    /// ones the registry needs, `readme` padded to `readme_len` bytes.
    fn rich_body(version: &str, readme_len: usize) -> Value {
        let tarball = format!("left-pad {version}");
        let mut body = publish_body("left-pad", version, "latest", tarball.as_bytes());
        let manifest = &mut body["versions"][version];
        manifest["description"] = json!("pads strings");
        manifest["readme"] = json!("r".repeat(readme_len));
        manifest["dependencies"] = json!({ "right-pad": "^1.0.0" });
        manifest["scripts"] = json!({ "test": "node test.js", "postinstall": "node setup.js" });
        manifest["engines"] = json!({ "node": ">=18" });
        body
    }

    async fn publish_all(env: &Env, bodies: &[Value]) {
        for body in bodies {
            let answer = publish(env, LEFT_PAD, "alice", &alice_ns(), body).await;
            assert_eq!(answer.status, StatusCode::CREATED, "{:?}", answer.body);
        }
    }

    /// The document the packument built in memory before it was streamed:
    /// each manifest as published, its `dist` the verified hashes plus this
    /// registry's tarball URL.
    fn expected_full(bodies: &[Value]) -> Value {
        let mut versions = serde_json::Map::new();
        let mut latest = Value::Null;
        for body in bodies {
            let (version, manifest) = body["versions"].as_object().unwrap().iter().next().unwrap();
            let mut manifest = manifest.clone();
            manifest["dist"]["tarball"] = json!(format!("{REGISTRY}left-pad/-/left-pad-{version}.tgz"));
            versions.insert(version.clone(), manifest);
            latest = json!(version);
        }
        json!({
            "_id": "left-pad",
            "name": "left-pad",
            "dist-tags": { "latest": latest },
            "versions": versions,
        })
    }

    /// The full document cut down as npm/registry describes the abbreviated
    /// one: no `_id`, and of each version only what installing needs, with
    /// `hasInstallScript` standing for the `postinstall` script.
    fn expected_abbreviated(bodies: &[Value]) -> Value {
        let mut doc = expected_full(bodies);
        doc.as_object_mut().unwrap().remove("_id");
        for manifest in doc["versions"].as_object_mut().unwrap().values_mut() {
            let manifest = manifest.as_object_mut().unwrap();
            for heavy in ["description", "readme", "scripts"] {
                assert!(manifest.remove(heavy).is_some(), "{heavy}");
            }
            manifest.insert("hasInstallScript".to_string(), json!(true));
        }
        doc
    }

    /// The document without the publish times, which depend on the clock, and
    /// without `_rev`; `tests/registry/web_removal.rs` checks what that is for.
    fn without_times(mut doc: Value) -> Value {
        let doc_fields = doc.as_object_mut().unwrap();
        doc_fields.remove("_rev");
        doc_fields.remove("time");
        doc_fields.remove("modified");
        doc
    }

    /// What npm sends for `npm install`.
    const INSTALL_ACCEPT: &str = "application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8, */*";

    fn packument_request(accept: Option<&str>) -> Request<Body> {
        let builder =
            forwarded(Method::GET, LEFT_PAD, Some("reader"), &alice_ns()).header(NPM_REGISTRY_URL_HEADER, REGISTRY);
        match accept {
            Some(accept) => builder.header(header::ACCEPT, accept),
            None => builder,
        }
        .body(Body::empty())
        .unwrap()
    }

    /// The body as the server hands it over, one item per chunk.
    async fn body_chunks(response: axum::response::Response) -> Vec<Result<Bytes, axum::Error>> {
        use futures::StreamExt;
        response.into_body().into_data_stream().collect().await
    }

    fn joined(chunks: &[Result<Bytes, axum::Error>]) -> Vec<u8> {
        chunks
            .iter()
            .filter_map(|c| c.as_ref().ok())
            .flat_map(|c| c.iter().copied())
            .collect()
    }

    #[tokio::test]
    async fn a_packument_past_one_listing_page_is_the_same_document_a_version_at_a_time_in_both_forms() {
        let env = env().await;
        let bodies: Vec<_> = (0..120).map(|i| rich_body(&format!("1.0.{i}"), 16)).collect();
        publish_all(&env, &bodies).await;

        let response = env.app.clone().oneshot(packument_request(None)).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let chunks = body_chunks(response).await;
        assert!(chunks.iter().all(Result::is_ok));
        // The head, one chunk per version, the closing braces.
        assert_eq!(chunks.len(), 122);
        let doc: Value = serde_json::from_slice(&joined(&chunks)).unwrap();
        assert_eq!(doc["time"].as_object().unwrap().len(), 122);
        assert_eq!(without_times(doc), expected_full(&bodies));

        let full = send(&env, packument_request(Some("application/json"))).await;
        assert_eq!(without_times(full.json()), expected_full(&bodies));
        assert_eq!(full.headers[header::VARY], "accept, npm-command");

        let response = env
            .app
            .clone()
            .oneshot(packument_request(Some(INSTALL_ACCEPT)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(response.headers()[header::VARY], "accept, npm-command");
        let chunks = body_chunks(response).await;
        assert_eq!(chunks.len(), 122);
        let doc: Value = serde_json::from_slice(&joined(&chunks)).unwrap();
        assert!(doc["modified"].is_string());
        assert_eq!(without_times(doc), expected_abbreviated(&bodies));

        let refused_abbreviated = "application/vnd.npm.install-v1+json;q=0, application/json";
        let doc = send(&env, packument_request(Some(refused_abbreviated))).await.json();
        assert_eq!(without_times(doc), expected_full(&bodies));
    }

    /// Rewrites the publish time of `version` (and of the package, when
    /// `created` is given) through the storage API, since the clock of a
    /// publish can't be set.
    async fn restamp(env: &Env, stamps: &[(&str, &str)], created: &str) {
        use gitquarry_artifacts::storage::package as store;
        let (backend, cipher) = (env.state.backend.as_ref(), &env.state.cipher);
        for (version, stamp) in stamps {
            let (meta, etag) = store::get_package_version(backend, cipher, "npm", "left-pad", version)
                .await
                .unwrap();
            let mut meta = meta.unwrap();
            meta.uploaded_at = (*stamp).to_string();
            let written = store::put_package_version(backend, cipher, "npm", "left-pad", &meta, etag.as_deref())
                .await
                .unwrap();
            assert!(matches!(written, s3db::Cas::Ok));
        }
        let (meta, etag) = store::get_package(backend, cipher, "npm", "left-pad").await.unwrap();
        let mut meta = meta.unwrap();
        meta.created_at = created.to_string();
        let written = store::put_package(backend, cipher, "npm", "left-pad", &meta, etag.as_deref())
            .await
            .unwrap();
        assert!(matches!(written, s3db::Cas::Ok));
    }

    #[tokio::test]
    async fn the_packument_dates_every_version_so_npm_can_filter_by_age() {
        let env = env().await;
        let bodies: Vec<_> = ["1.0.0", "1.1.0", "2.0.0"].iter().map(|v| rich_body(v, 16)).collect();
        publish_all(&env, &bodies).await;
        // The epoch, a leap day, and a year-end second.
        restamp(
            &env,
            &[("1.0.0", "1709210096"), ("1.1.0", "0"), ("2.0.0", "1767225599")],
            "1709210000",
        )
        .await;

        let full = send(&env, packument_request(None)).await.json();
        assert_eq!(
            full["time"],
            json!({
                "created": "2024-02-29T12:33:20Z",
                "modified": "2025-12-31T23:59:59Z",
                "1.0.0": "2024-02-29T12:34:56Z",
                "1.1.0": "1970-01-01T00:00:00Z",
                "2.0.0": "2025-12-31T23:59:59Z",
            })
        );
        assert!(full.get("modified").is_none());

        let abbreviated = send(&env, packument_request(Some(INSTALL_ACCEPT))).await.json();
        assert_eq!(abbreviated["modified"], "2025-12-31T23:59:59Z");
        assert!(abbreviated.get("time").is_none());
    }

    #[tokio::test]
    async fn a_publish_is_dated_with_the_moment_it_happened() {
        let env = env().await;
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        publish_all(&env, &[rich_body("1.0.0", 16), rich_body("1.0.1", 16)]).await;
        let after = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let doc = send(&env, packument_request(None)).await.json();

        let time = doc["time"].as_object().unwrap();
        assert_eq!(time.len(), 4);
        for key in ["created", "modified", "1.0.0", "1.0.1"] {
            let stamp = time[key].as_str().unwrap();
            assert_eq!(stamp.len(), 20, "{stamp}");
            assert!(stamp.ends_with('Z') && stamp.as_bytes()[10] == b'T', "{stamp}");
        }
        let secs = |key: &str| -> u64 { iso_to_secs(time[key].as_str().unwrap()) };
        for key in ["created", "modified", "1.0.0", "1.0.1"] {
            assert!((before..=after).contains(&secs(key)), "{key}");
        }
        assert!(secs("1.0.0") <= secs("1.0.1"));
        assert_eq!(secs("modified"), secs("1.0.1"));
        let abbreviated = send(&env, packument_request(Some(INSTALL_ACCEPT))).await.json();
        assert_eq!(abbreviated["modified"], time["modified"]);
    }

    /// Inverse of the formatting, written differently (a day count by
    /// walking years) so the two don't share a mistake.
    fn iso_to_secs(iso: &str) -> u64 {
        let field = |range: std::ops::Range<usize>| iso[range].parse::<u64>().unwrap();
        let (year, month, day) = (field(0..4), field(5..7), field(8..10));
        let leap = |y: u64| (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400);
        let mut days: u64 = (1970..year).map(|y| if leap(y) { 366 } else { 365 }).sum();
        let lengths = [
            31,
            if leap(year) { 29 } else { 28 },
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        days += lengths[..month as usize - 1].iter().sum::<u64>() + day - 1;
        days * 86_400 + field(11..13) * 3600 + field(14..16) * 60 + field(17..19)
    }

    /// Memory can't be measured from here; what is asserted is that the body
    /// leaves the handler in pieces no larger than one version's entry, so
    /// the document is never handed over whole.
    #[tokio::test]
    async fn large_versions_are_sent_one_record_per_chunk() {
        let limits = Limits {
            quota_bytes: 1 << 30,
            ..LIMITS
        };
        let env = env_with(limits, fake_core().await).await;
        let bodies: Vec<_> = (0..12).map(|i| rich_body(&format!("2.0.{i}"), 200_000)).collect();
        publish_all(&env, &bodies).await;

        let response = env.app.clone().oneshot(packument_request(None)).await.unwrap();

        let chunks = body_chunks(response).await;
        let largest = chunks.iter().map(|c| c.as_ref().unwrap().len()).max().unwrap();
        assert!(largest < s3db::MAX_OBJECT_BYTES, "{largest}");
        let total = joined(&chunks).len();
        assert!(total > 10 * largest, "{total} in chunks of up to {largest}");
        let doc: Value = serde_json::from_slice(&joined(&chunks)).unwrap();
        assert_eq!(without_times(doc), expected_full(&bodies));
    }

    #[tokio::test]
    async fn a_version_that_stops_decrypting_after_the_headers_aborts_the_body() {
        let env = env().await;
        let bodies: Vec<_> = (0..3).map(|i| rich_body(&format!("1.0.{i}"), 16)).collect();
        publish_all(&env, &bodies).await;

        let response = env.app.clone().oneshot(packument_request(None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        corrupt_version(&env, "1.0.2").await;

        let chunks = body_chunks(response).await;

        assert!(chunks.last().unwrap().is_err());
        assert!(serde_json::from_slice::<Value>(&joined(&chunks)).is_err());
    }

    async fn corrupt_version(env: &Env, version: &str) {
        let keys = env
            .state
            .backend
            .list_prefix("artifacts/pkg/npm/left-pad/versions/")
            .await
            .unwrap();
        let (key, _) = keys.iter().find(|(key, _)| key.contains(version)).unwrap();
        let (_, etag) = env.state.backend.get(key).await.unwrap();
        let written = env
            .state
            .backend
            .put_cas(key, b"not sealed".to_vec(), etag.as_deref())
            .await
            .unwrap();
        assert!(matches!(written, s3db::Cas::Ok));
    }

    #[tokio::test]
    async fn a_packument_over_max_packument_bytes_is_413_and_one_that_grows_past_it_is_cut_off() {
        let limits = Limits {
            max_packument_bytes: 8192,
            ..LIMITS
        };
        let env = env_with(limits, fake_core().await).await;
        publish_all(&env, &[rich_body("1.0.0", 3000), rich_body("1.0.1", 3000)]).await;
        assert_eq!(send(&env, packument_request(None)).await.status, StatusCode::OK);

        let response = env.app.clone().oneshot(packument_request(None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        publish_all(&env, &[rich_body("1.0.2", 3000)]).await;
        let chunks = body_chunks(response).await;
        assert!(chunks.last().unwrap().is_err());
        assert!(serde_json::from_slice::<Value>(&joined(&chunks)).is_err());

        let refused = send(&env, packument_request(None)).await;
        assert_eq!(refused.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(refused.code(), "packument_too_large");
        assert_eq!(refused.headers[header::CONTENT_TYPE], "application/json");
        // Without the readmes, what npm install asks for still fits.
        let abbreviated = send(&env, packument_request(Some(INSTALL_ACCEPT))).await;
        assert_eq!(abbreviated.status, StatusCode::OK);
        assert_eq!(abbreviated.json()["versions"].as_object().unwrap().len(), 3);

        // npm 11 resolving a new dependency asks for the full form, and an
        // install must not end in the 413.
        for command in ["install", "ci"] {
            let mut request = packument_request(Some("application/json"));
            request.headers_mut().insert("npm-command", command.parse().unwrap());
            let installed = send(&env, request).await;
            assert_eq!(installed.status, StatusCode::OK, "npm-command: {command}");
            assert_eq!(installed.headers[header::VARY], "accept, npm-command");
            let versions = installed.json()["versions"].as_object().unwrap().clone();
            assert_eq!(versions.len(), 3);
            assert!(versions.values().all(|v| v.get("readme").is_none()));
        }
        let mut view = packument_request(None);
        view.headers_mut().insert("npm-command", "view".parse().unwrap());
        assert_eq!(send(&env, view).await.status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn a_version_that_does_not_decrypt_is_500_before_any_of_the_packument_is_sent() {
        let env = env().await;
        publish_all(&env, &[rich_body("1.0.0", 16), rich_body("1.0.1", 16)]).await;
        corrupt_version(&env, "1.0.1").await;

        let answer = send(&env, packument_request(None)).await;

        assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(answer.code(), "internal");
    }

    fn slow_raw(version: &str) -> axum::http::request::Builder {
        forwarded(
            Method::PUT,
            &format!("/_packages/raw/slow/{version}/slow.bin"),
            Some("alice"),
            &alice_ns(),
        )
    }

    async fn probe(env: &Env, version: &str) -> Answer {
        let body = publish_body("probe", version, "latest", b"probe");
        publish(env, "/_packages/npm/probe", "alice", &alice_ns(), &body).await
    }

    #[tokio::test]
    async fn a_publish_past_the_limit_is_503_while_slow_bodies_hold_their_slots() {
        let limits = Limits {
            max_concurrent_publishes: 2,
            download_idle_timeout_secs: 60,
            ..LIMITS
        };
        let env = env_with(limits, fake_core().await).await;

        let first = SlowPublish::start(&env, slow_raw("1.0.0"), b"slow", b"-").await;
        let second = SlowPublish::start(&env, slow_raw("2.0.0"), b"slow", b"-").await;
        assert_busy(&probe(&env, "1.0.0").await);

        assert_eq!(first.finish(b"1").await.status, StatusCode::CREATED);
        assert_eq!(probe(&env, "1.0.0").await.status, StatusCode::CREATED);
        second.abandon().await;

        // Both start reading only if both slots came back: a leaked one
        // would refuse one of them before it read its body.
        let third = SlowPublish::start(&env, slow_raw("3.0.0"), b"slow", b"-").await;
        let fourth = SlowPublish::start(&env, slow_raw("4.0.0"), b"slow", b"-").await;
        assert_busy(&probe(&env, "1.0.1").await);
        assert_eq!(third.finish(b"3").await.status, StatusCode::CREATED);
        assert_eq!(fourth.finish(b"4").await.status, StatusCode::CREATED);
        assert_eq!(probe(&env, "1.0.1").await.status, StatusCode::CREATED);
    }

    /// Core as it answers somebody whose permission is taken away after it has
    /// been asked about `times` times.
    async fn core_that_says_yes(times: usize) -> String {
        let asked = Arc::new(AtomicUsize::new(0));
        let app = Router::new().fallback(move || {
            let ok = asked.fetch_add(1, Ordering::SeqCst) < times;
            async move { axum::Json(json!({ "ok": ok })) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/_internal")
    }

    #[tokio::test]
    async fn a_publish_is_judged_again_when_its_body_is_in() {
        let widget = serde_json::to_vec(&publish_body("widget", "1.0.0", "latest", b"widget")).unwrap();
        let tool = b"tool".to_vec();
        for (uri, body) in [(TOOL, tool), ("/_packages/npm/widget", widget)] {
            for (times, expected) in [(1, StatusCode::FORBIDDEN), (3, StatusCode::CREATED)] {
                let env = env_with(LIMITS, core_that_says_yes(times).await).await;

                let answer = put_raw(&env, uri, "alice", &alice_ns(), &body).await;

                assert_eq!(answer.status, expected, "{uri}: {:?}", answer.body);
                let stored = env.state.backend.list_prefix("").await.unwrap();
                assert_eq!(
                    stored.is_empty(),
                    expected == StatusCode::FORBIDDEN,
                    "{uri}: {stored:?}"
                );
            }
        }
    }

    mod scope {
        use super::*;
        use gitquarry_artifacts::domain::package::{self as domain, NewPackageFile, NewPackageVersion};
        use gitquarry_artifacts::storage::{package, quota};

        const SQUAT: &str = "/_packages/npm/@alice%2fsquat";

        async fn charged(env: &Env, owner: &str) -> u64 {
            let owner: NamespaceOwner = owner.parse().unwrap();
            quota::used_bytes(env.state.backend.as_ref(), &env.state.cipher, &owner)
                .await
                .unwrap()
        }

        async fn stored(env: &Env, name: &str) -> bool {
            package::get_package(env.state.backend.as_ref(), &env.state.cipher, "npm", name)
                .await
                .unwrap()
                .0
                .is_some()
        }

        #[tokio::test]
        async fn another_namespace_cannot_take_a_scope_and_its_owner_still_can() {
            let env = env().await;
            let body = publish_body("@alice/squat", "1.0.0", "latest", b"squat");
            let refused = publish(&env, SQUAT, "bob", &bob_ns(), &body).await;
            assert_eq!(refused.status, StatusCode::FORBIDDEN);
            assert_eq!(refused.code(), "scope_mismatch");
            assert!(
                refused.json()["hint"]
                    .as_str()
                    .unwrap()
                    .contains("/_packages/alice/npm/")
            );
            assert!(!stored(&env, "@alice/squat").await);
            assert_eq!(charged(&env, &bob_ns()).await, 0);

            let mine = publish(&env, SQUAT, "alice", &alice_ns(), &body).await;
            assert_eq!(mine.status, StatusCode::CREATED, "{:?}", mine.body);
        }

        #[tokio::test]
        async fn unscoped_names_stay_first_come_across_namespaces() {
            let env = env().await;
            let uri = "/_packages/npm/left-pad";
            let body = publish_body("left-pad", "1.0.0", "latest", b"v1");
            assert_eq!(
                publish(&env, uri, "bob", &bob_ns(), &body).await.status,
                StatusCode::CREATED
            );
            let taken = publish(&env, uri, "alice", &alice_ns(), &body).await;
            assert_eq!(taken.status, StatusCode::CONFLICT);
            assert_eq!(taken.code(), "package_name_taken");
        }

        #[tokio::test]
        async fn a_nested_group_publishes_no_scope_not_even_its_last_segment_or_parent() {
            let env = env().await;
            for (uri, name) in [
                ("/_packages/npm/@sub%2fwidget", "@sub/widget"),
                ("/_packages/npm/@acme%2fwidget", "@acme/widget"),
            ] {
                let body = publish_body(name, "1.0.0", "latest", b"nested");
                let refused = publish(&env, uri, "alice", &acme_sub_ns(), &body).await;
                assert_eq!(refused.status, StatusCode::FORBIDDEN, "{name}");
                assert_eq!(refused.code(), "scope_mismatch");
                assert!(!stored(&env, name).await);
            }
            assert_eq!(charged(&env, &acme_sub_ns()).await, 0);

            let unscoped = publish_body("sub-widget", "1.0.0", "latest", b"nested");
            let published = publish(&env, "/_packages/npm/sub-widget", "alice", &acme_sub_ns(), &unscoped).await;
            assert_eq!(published.status, StatusCode::CREATED, "{:?}", published.body);
        }

        #[tokio::test]
        async fn a_scoped_package_from_before_the_rule_stays_its_owner_s() {
            let env = env().await;
            let source = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(source.path(), b"legacy").unwrap();
            let bob: NamespaceOwner = bob_ns().parse().unwrap();
            domain::publish_version(
                env.state.backend.as_ref(),
                &env.state.cipher,
                &Removals::default(),
                &LIMITS,
                "npm",
                "@alice/squat",
                NewPackageVersion {
                    owner: &bob,
                    version: "1.0.0",
                    files: vec![NewPackageFile {
                        filename: "squat-1.0.0.tgz",
                        source: source.path(),
                        sha256: None,
                    }],
                    format_metadata: json!({ "name": "@alice/squat", "version": "1.0.0" }),
                    uploaded_by: "bob",
                    guard: None,
                },
            )
            .await
            .unwrap();

            let doc = packument(&env, SQUAT, Some("bob"), &bob_ns()).await;
            assert_eq!(doc.status, StatusCode::OK);
            let next = publish_body("@alice/squat", "1.1.0", "latest", b"legacy 2");
            let answer = publish(&env, SQUAT, "bob", &bob_ns(), &next).await;
            assert_eq!(answer.status, StatusCode::CREATED, "{:?}", answer.body);

            let theirs = publish(&env, SQUAT, "alice", &alice_ns(), &next).await;
            assert_eq!(theirs.status, StatusCode::CONFLICT);
            assert_eq!(theirs.code(), "package_name_taken");
        }

        #[tokio::test]
        async fn a_publish_without_the_namespace_name_is_400() {
            let env = env().await;
            let body = publish_body("@alice/squat", "1.0.0", "latest", b"squat");
            let mut request = forwarded(Method::PUT, SQUAT, Some("alice"), &alice_ns())
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap();
            request.headers_mut().remove(NAMESPACE_HEADER);
            let answer = send(&env, request).await;
            assert_eq!(answer.status, StatusCode::BAD_REQUEST);
            assert_eq!(answer.code(), "invalid_parameter");
            assert!(!stored(&env, "@alice/squat").await);
        }
    }
}

/// The decode error of a record quotes the value it couldn't use (#1071).
#[test]
fn a_damaged_package_record_is_logged_by_name_and_without_what_it_holds() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let logged = gitquarry_test_support::warnings_and_errors(|| {
        runtime.block_on(async {
            let env = env().await;
            let uri = "/_packages/raw/site/1.0.0/index.html";
            let put = put_raw(&env, uri, "alice", &alice_ns(), b"<p>").await;
            assert_eq!(put.status, StatusCode::CREATED);
            let (backend, cipher) = (env.state.backend.as_ref(), &env.state.cipher);
            let records = s3db::Collection::new("artifacts/pkg/raw/meta");
            let (record, etag) = records.get::<serde_json::Value>(backend, cipher, "site").await.unwrap();
            let mut record = record.unwrap();
            record["owner"]["kind"] = "a-stored-secret".into();
            let _ = records
                .put(backend, cipher, "site", &record, etag.as_deref())
                .await
                .unwrap();
            let answer = get_as(&env, Method::GET, uri, Some("alice"), &alice_ns()).await;
            assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
        });
    });
    assert!(logged.contains("artifacts/pkg/raw/meta/site"), "{logged}");
    assert!(!logged.contains("a-stored-secret"), "{logged}");
}
