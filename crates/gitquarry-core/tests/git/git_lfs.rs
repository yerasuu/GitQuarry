//! Git LFS over the real git-smart-HTTP entry point: every request goes
//! through `git::http::middleware` on a real socket (it extracts a real
//! `ConnectInfo`), so routing, `authorize` and the LFS handlers are exercised
//! together, exactly as a `git lfs` client reaches them.

use axum::http::{StatusCode, header};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::user;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::config::LfsSection;
use gitquarry_core::git::LfsLimits;
use gitquarry_core::storage::entities::{RepoConfig, Visibility};
use gitquarry_core::storage::settings;
use gitquarry_test_support::PASSWORD;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Mirrors `git::lfs::BATCH_CONTENT_TYPE`, hardcoded so the test pins the
/// wire value the Git LFS spec mandates rather than whatever the source says.
const LFS_JSON: &str = "application/vnd.git-lfs+json";

/// Private: every operation needs a credential.
const PRIVATE: &str = "team/proj";
/// Public: reads are open to anonymous callers, writes still need one.
const PUBLIC: &str = "team/open";

struct Server {
    base: String,
    addr: std::net::SocketAddr,
    ctx: Arc<AppContext>,
    client: reqwest::Client,
    _dir: tempfile::TempDir,
}

async fn create_repo(ctx: &AppContext, full_name: &str, visibility: Visibility) {
    let resolved = ctx.create_repo(full_name).await.unwrap().unwrap();
    let config = RepoConfig {
        uid: resolved.uid.clone(),
        full_name: full_name.to_string(),
        visibility,
        ..Default::default()
    };
    let _ = settings::put_repo_config(
        ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        None,
        &ctx.cipher,
    )
    .await
    .unwrap();
}

async fn create_user(ctx: &AppContext, username: &str, perm: Permission) {
    gitquarry_test_support::user(ctx, username, false).await;
    for repo in [PRIVATE, PUBLIC] {
        let _ = user::set_repo_perm(ctx, username, repo, Some(perm), gitquarry_i18n::Locale::En)
            .await
            .unwrap();
    }
}

/// alice and bob can push (`Developer`), carol can only read (`Reporter`).
async fn start() -> Server {
    start_with(LfsSection::default()).await
}

async fn start_with(lfs: LfsSection) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(AppContext {
        lfs_limits: LfsLimits::new(&lfs),
        ..gitquarry_test_support::ctx(dir.path())
    });
    create_repo(&ctx, PRIVATE, Visibility::Private).await;
    create_repo(&ctx, PUBLIC, Visibility::Public).await;
    create_user(&ctx, "alice", Permission::Developer).await;
    create_user(&ctx, "bob", Permission::Developer).await;
    create_user(&ctx, "carol", Permission::Reporter).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // `.fallback()` before `.layer()`: a layer only wraps what the router
    // already has, so the middleware must come last to cover the fallback.
    let app =
        axum::Router::new()
            .fallback(|| async { StatusCode::NOT_FOUND })
            .layer(axum::middleware::from_fn_with_state(
                Arc::clone(&ctx),
                gitquarry_core::git::http::middleware,
            ));
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    Server {
        base: format!("http://{addr}"),
        addr,
        ctx,
        client: patient_client(),
        _dir: dir,
    }
}

/// An upload's body waits unread behind its password check, and those queue
/// four at a time for the whole process, every test's together. Reqwest
/// sets a `TCP_USER_TIMEOUT` of 30 s by default, past which the
/// kernel drops a connection whose peer isn't reading, with `ETIMEDOUT`.
fn patient_client() -> reqwest::Client {
    reqwest::Client::builder().tcp_user_timeout(None).build().unwrap()
}

impl Server {
    fn url(&self, repo: &str, rest: &str) -> String {
        format!("{}/{repo}/info/lfs/{rest}", self.base)
    }

    fn post(
        &self,
        repo: &str,
        rest: &str,
        who: Option<&str>,
        body: impl Into<reqwest::Body>,
    ) -> reqwest::RequestBuilder {
        authed(self.client.post(self.url(repo, rest)), who)
            .header(header::CONTENT_TYPE, LFS_JSON)
            .body(body)
    }

    async fn batch(&self, repo: &str, who: Option<&str>, operation: &str, oid: &str, size: u64) -> reqwest::Response {
        let body = format!(r#"{{"operation":"{operation}","objects":[{{"oid":"{oid}","size":{size}}}]}}"#);
        self.post(repo, "objects/batch", who, body).send().await.unwrap()
    }

    async fn put_object(&self, repo: &str, who: Option<&str>, oid: &str, bytes: Vec<u8>) -> reqwest::Response {
        authed(self.client.put(self.url(repo, &format!("objects/{oid}"))), who)
            .body(bytes)
            .send()
            .await
            .unwrap()
    }

    async fn get_object(&self, repo: &str, who: Option<&str>, oid: &str) -> reqwest::Response {
        authed(self.client.get(self.url(repo, &format!("objects/{oid}"))), who)
            .send()
            .await
            .unwrap()
    }

    async fn create_lock(&self, repo: &str, who: &str, path: &str) -> reqwest::Response {
        self.post(repo, "locks", Some(who), format!(r#"{{"path":"{path}"}}"#))
            .send()
            .await
            .unwrap()
    }

    async fn list_locks(&self, repo: &str, who: Option<&str>, query: &str) -> reqwest::Response {
        authed(self.client.get(format!("{}{query}", self.url(repo, "locks"))), who)
            .header(header::ACCEPT, LFS_JSON)
            .send()
            .await
            .unwrap()
    }

    async fn unlock(&self, repo: &str, who: Option<&str>, id: &str, body: &'static str) -> reqwest::Response {
        self.post(repo, &format!("locks/{id}/unlock"), who, body)
            .send()
            .await
            .unwrap()
    }

    async fn repo_config(&self, repo: &str) -> RepoConfig {
        let resolved = self.ctx.resolve_repo(repo).await.unwrap().unwrap();
        resolved.remote.get_repo_config().await.unwrap().0
    }
}

fn authed(req: reqwest::RequestBuilder, who: Option<&str>) -> reqwest::RequestBuilder {
    match who {
        Some(username) => req.basic_auth(username, Some(PASSWORD)),
        None => req,
    }
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn content_type(resp: &reqwest::Response) -> &str {
    resp.headers().get(header::CONTENT_TYPE).unwrap().to_str().unwrap()
}

/// Asserts the spec's top-level error envelope (`{"message": ...}` as
/// `application/vnd.git-lfs+json`) that an LFS client parses on any non-2xx.
async fn assert_lfs_error(resp: reqwest::Response, status: StatusCode) -> String {
    assert_eq!(resp.status(), status);
    assert_eq!(content_type(&resp), LFS_JSON);
    let json: serde_json::Value = resp.json().await.unwrap();
    json["message"].as_str().unwrap().to_string()
}

async fn json(resp: reqwest::Response) -> serde_json::Value {
    assert!(resp.status().is_success(), "status {}", resp.status());
    assert_eq!(content_type(&resp), LFS_JSON);
    resp.json().await.unwrap()
}

async fn lock_count(server: &Server) -> usize {
    json(server.list_locks(PRIVATE, Some("alice"), "").await).await["locks"]
        .as_array()
        .unwrap()
        .len()
}

#[tokio::test]
async fn anonymous_on_a_private_repo_gets_a_401_lfs_error_with_a_basic_challenge() {
    let server = start().await;
    let oid = "a".repeat(64);
    let responses = [
        server.batch(PRIVATE, None, "download", &oid, 5).await,
        server.get_object(PRIVATE, None, &oid).await,
        server.list_locks(PRIVATE, None, "").await,
        server.post(PRIVATE, "locks/verify", None, "{}").send().await.unwrap(),
    ];
    for resp in responses {
        assert_eq!(
            resp.headers().get(header::WWW_AUTHENTICATE).unwrap(),
            "Basic realm=\"gitquarry\""
        );
        assert_lfs_error(resp, StatusCode::UNAUTHORIZED).await;
    }
}

#[tokio::test]
async fn a_reader_can_download_but_every_write_is_a_403_lfs_error() {
    let server = start().await;
    let bytes = b"hello".to_vec();
    let oid = hex_sha256(&bytes);

    // Reads: batch download (and any operation that isn't "upload"),
    // object GET, lock list and verify only need `Reporter`.
    for operation in ["download", "", "bogus"] {
        let resp = server.batch(PRIVATE, Some("carol"), operation, &oid, 5).await;
        assert_eq!(resp.status(), StatusCode::OK, "operation {operation:?}");
    }
    assert_eq!(
        server.get_object(PRIVATE, Some("carol"), &oid).await.status(),
        StatusCode::NOT_FOUND
    );
    json(server.list_locks(PRIVATE, Some("carol"), "").await).await;
    json(
        server
            .post(PRIVATE, "locks/verify", Some("carol"), "{}")
            .send()
            .await
            .unwrap(),
    )
    .await;

    // Writes: batch upload, object PUT, lock create and unlock need `Developer`.
    assert_lfs_error(
        server.batch(PRIVATE, Some("carol"), "upload", &oid, 5).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_lfs_error(
        server.put_object(PRIVATE, Some("carol"), &oid, bytes).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_lfs_error(
        server.create_lock(PRIVATE, "carol", "a.psd").await,
        StatusCode::FORBIDDEN,
    )
    .await;
    json(server.create_lock(PRIVATE, "alice", "a.psd").await).await;
    assert_lfs_error(
        server.unlock(PRIVATE, Some("carol"), "1", r#"{"force":true}"#).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(lock_count(&server).await, 1);

    // The refused PUT stored nothing.
    let listed = json(server.batch(PRIVATE, Some("alice"), "download", &oid, 5).await).await;
    assert_eq!(listed["objects"][0]["error"]["code"], 404);
}

#[tokio::test]
async fn the_batch_operation_is_read_from_the_body_ignoring_unknown_fields() {
    let server = start().await;
    let oid = "a".repeat(64);
    let upload = format!(
        r#"{{"operation":"upload","ref":{{"name":"refs/heads/main"}},"objects":[{{"oid":"{oid}","size":5}}]}}"#
    );
    let resp = server
        .post(PRIVATE, "objects/batch", Some("carol"), upload.clone())
        .send()
        .await
        .unwrap();
    assert_lfs_error(resp, StatusCode::FORBIDDEN).await;
    let resp = server
        .post(PRIVATE, "objects/batch", Some("alice"), upload)
        .send()
        .await
        .unwrap();
    assert!(json(resp).await["objects"][0]["actions"]["upload"]["href"].is_string());

    let download = format!(r#"{{"operation":"download","ref":{{"name":"x"}},"objects":[{{"oid":"{oid}","size":5}}]}}"#);
    let resp = server
        .post(PRIVATE, "objects/batch", Some("carol"), download)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_malformed_batch_is_authorized_as_a_read_then_rejected_with_a_422_lfs_error() {
    let server = start().await;
    // A reader gets past authorization (an unparseable operation never
    // demands more than read) and then hits the full parse's 422, not a 403.
    for body in ["not json", r#"{"objects":[]}"#] {
        let resp = server
            .post(PRIVATE, "objects/batch", Some("carol"), body)
            .send()
            .await
            .unwrap();
        assert_lfs_error(resp, StatusCode::UNPROCESSABLE_ENTITY).await;
    }
    // ...and on a private repo it still needs a credential at all.
    let resp = server
        .post(PRIVATE, "objects/batch", None, "not json")
        .send()
        .await
        .unwrap();
    assert_lfs_error(resp, StatusCode::UNAUTHORIZED).await;
}

#[tokio::test]
async fn anonymous_can_read_a_public_repo_but_writes_still_need_a_credential() {
    let server = start().await;
    let bytes = b"public blob".to_vec();
    let oid = hex_sha256(&bytes);
    assert_eq!(
        server
            .put_object(PUBLIC, Some("alice"), &oid, bytes.clone())
            .await
            .status(),
        StatusCode::OK
    );

    let resp = server.get_object(PUBLIC, None, &oid).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.bytes().await.unwrap().as_ref(), bytes.as_slice());
    assert_eq!(
        server.batch(PUBLIC, None, "download", &oid, 11).await.status(),
        StatusCode::OK
    );
    json(server.list_locks(PUBLIC, None, "").await).await;

    assert_lfs_error(
        server.batch(PUBLIC, None, "upload", &oid, 11).await,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    assert_lfs_error(
        server.put_object(PUBLIC, None, &oid, bytes).await,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    assert_lfs_error(
        server
            .post(PUBLIC, "locks", None, r#"{"path":"a.psd"}"#)
            .send()
            .await
            .unwrap(),
        StatusCode::UNAUTHORIZED,
    )
    .await;
    assert_lfs_error(server.unlock(PUBLIC, None, "1", "{}").await, StatusCode::UNAUTHORIZED).await;
}

#[tokio::test]
async fn batch_reports_missing_objects_on_download_and_skips_upload_once_stored() {
    let server = start().await;
    let bytes = b"hello".to_vec();
    let oid = hex_sha256(&bytes);
    let href_suffix = format!("{PRIVATE}/info/lfs/objects/{oid}");

    // Download of an object that doesn't exist yet: no action, an error.
    let parsed = json(server.batch(PRIVATE, Some("alice"), "download", &oid, 5).await).await;
    assert_eq!(parsed["objects"][0]["error"]["code"], 404);
    assert!(parsed["objects"][0]["actions"].is_null());

    // Upload of the same, not-yet-existing object: an upload action.
    let parsed = json(server.batch(PRIVATE, Some("alice"), "upload", &oid, 5).await).await;
    let href = parsed["objects"][0]["actions"]["upload"]["href"].as_str().unwrap();
    assert!(href.ends_with(&href_suffix), "{href}");

    // Follow that action for real, then re-batch as "upload": no action
    // needed (already stored), matching the spec's convention.
    assert_eq!(
        server.put_object(PRIVATE, Some("alice"), &oid, bytes).await.status(),
        StatusCode::OK
    );
    let parsed = json(server.batch(PRIVATE, Some("alice"), "upload", &oid, 5).await).await;
    assert!(parsed["objects"][0]["actions"].is_null());
    assert!(parsed["objects"][0]["error"].is_null());

    // And "download" now succeeds with a download action.
    let parsed = json(server.batch(PRIVATE, Some("alice"), "download", &oid, 5).await).await;
    let href = parsed["objects"][0]["actions"]["download"]["href"].as_str().unwrap();
    assert!(href.ends_with(&href_suffix), "{href}");
}

#[tokio::test]
async fn batch_hrefs_follow_the_host_and_forwarded_proto_headers() {
    let server = start().await;
    let oid = "a".repeat(64);
    let body = format!(r#"{{"operation":"upload","objects":[{{"oid":"{oid}","size":5}}]}}"#);
    let href = |parsed: serde_json::Value| {
        parsed["objects"][0]["actions"]["upload"]["href"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let resp = server
        .post(PRIVATE, "objects/batch", Some("alice"), body.clone())
        .header(header::HOST, "gitquarry.example")
        .send()
        .await
        .unwrap();
    assert_eq!(
        href(json(resp).await),
        format!("http://gitquarry.example/{PRIVATE}/info/lfs/objects/{oid}")
    );

    let resp = server
        .post(PRIVATE, "objects/batch", Some("alice"), body)
        .header(header::HOST, "gitquarry.example")
        .header("x-forwarded-proto", "https")
        .send()
        .await
        .unwrap();
    assert_eq!(
        href(json(resp).await),
        format!("https://gitquarry.example/{PRIVATE}/info/lfs/objects/{oid}")
    );
}

/// git-lfs may not send to `http://` the credentials it has for `https://`.
#[tokio::test]
async fn batch_hrefs_take_the_scheme_of_the_public_url_when_the_proxy_names_none() {
    let server = start().await;
    let (mut stored, etag) = settings::get_settings(server.ctx.backend().as_ref(), &server.ctx.cipher)
        .await
        .unwrap();
    stored.public_url = Some("https://git.example.com".to_string());
    let _ = settings::put_settings(
        server.ctx.backend().as_ref(),
        &stored,
        etag.as_deref(),
        &server.ctx.cipher,
    )
    .await
    .unwrap();
    let oid = "a".repeat(64);
    let body = format!(r#"{{"operation":"upload","objects":[{{"oid":"{oid}","size":5}}]}}"#);

    for (host, proto, base) in [
        ("git.example.com", None, "https://git.example.com"),
        ("Git.Example.com:443", None, "https://Git.Example.com:443"),
        ("git.example.com", Some("http"), "http://git.example.com"),
        // Reached past the proxy, where nothing speaks TLS.
        ("192.168.1.5:8080", None, "http://192.168.1.5:8080"),
        ("git.example.com:8080", None, "http://git.example.com:8080"),
    ] {
        let mut request = server
            .post(PRIVATE, "objects/batch", Some("alice"), body.clone())
            .header(header::HOST, host);
        if let Some(proto) = proto {
            request = request.header("x-forwarded-proto", proto);
        }
        let answer = json(request.send().await.unwrap()).await;
        assert_eq!(
            answer["objects"][0]["actions"]["upload"]["href"],
            format!("{base}/{PRIVATE}/info/lfs/objects/{oid}"),
            "{host} {proto:?}"
        );
    }
}

/// HTTP/1.1 clients always send `Host`, so this speaks raw HTTP/1.0 to
/// reach the "no Host header" path: the batch can't build an `href` and
/// must refuse rather than hand out a relative or guessed URL.
#[tokio::test]
async fn batch_without_a_host_header_is_a_422() {
    let server = start().await;
    let body = r#"{"operation":"download","objects":[]}"#;
    let mut stream = tokio::net::TcpStream::connect(server.addr).await.unwrap();
    let request = format!(
        "POST /{PUBLIC}/info/lfs/objects/batch HTTP/1.0\r\nContent-Type: {LFS_JSON}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let status_line = response.lines().next().unwrap();
    assert!(status_line.contains(" 422 "), "{status_line}");
    assert!(
        response
            .to_ascii_lowercase()
            .contains(&format!("content-type: {LFS_JSON}"))
    );
    assert!(response.contains("missing Host header"));
}

#[tokio::test]
async fn upload_then_download_round_trips_the_exact_bytes_across_chunks() {
    let server = start().await;
    // Larger than the 64 KiB download chunk, so the body spans several.
    let bytes: Vec<u8> = (0..(200 * 1024)).map(|i| (i % 256) as u8).collect();
    let oid = hex_sha256(&bytes);

    let resp = server.put_object(PRIVATE, Some("alice"), &oid, bytes.clone()).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = server.get_object(PRIVATE, Some("carol"), &oid).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CONTENT_LENGTH).unwrap().to_str().unwrap(),
        bytes.len().to_string()
    );
    assert_eq!(resp.bytes().await.unwrap().as_ref(), bytes.as_slice());

    // A new object's size is charged to the repo's LFS usage.
    assert_eq!(server.repo_config(PRIVATE).await.lfs_bytes, bytes.len() as u64);
}

#[tokio::test]
async fn the_oid_is_matched_as_lowercase_hex_sha256() {
    let server = start().await;
    // sha256("") — a standard test vector, not derived from this code.
    let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let resp = server.put_object(PRIVATE, Some("alice"), empty, Vec::new()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = server.get_object(PRIVATE, Some("alice"), empty).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn upload_rejects_content_not_matching_the_declared_oid() {
    let server = start().await;
    let wrong_oid = "c".repeat(64);
    let message = assert_lfs_error(
        server
            .put_object(PRIVATE, Some("alice"), &wrong_oid, b"hello".to_vec())
            .await,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    assert!(message.contains("oid"), "{message}");

    // Nothing stored and nothing charged.
    assert_lfs_error(
        server.get_object(PRIVATE, Some("alice"), &wrong_oid).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(server.repo_config(PRIVATE).await.lfs_bytes, 0);
}

/// A Developer's upload is spooled to `TMPDIR` while it is hashed: past
/// `max_object_bytes` it is refused, whether `Content-Length` says so up
/// front or a chunked body only shows it as it streams.
#[tokio::test]
async fn an_upload_past_max_object_bytes_is_a_413_lfs_error() {
    const MAX: u64 = 1 << 20;
    let server = start_with(LfsSection {
        max_object_bytes: MAX,
        ..LfsSection::default()
    })
    .await;
    let bytes = vec![7u8; MAX as usize + 1];
    let oid = hex_sha256(&bytes);

    assert_lfs_error(
        server.put_object(PRIVATE, Some("alice"), &oid, bytes.clone()).await,
        StatusCode::PAYLOAD_TOO_LARGE,
    )
    .await;

    let auth = {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(format!("alice:{PASSWORD}"))
    };
    let mut stream = tokio::net::TcpStream::connect(server.addr).await.unwrap();
    let head = format!(
        "PUT /{PRIVATE}/info/lfs/objects/{oid} HTTP/1.1\r\nHost: x\r\nAuthorization: Basic {auth}\r\n\
         Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    for chunk in bytes.chunks(64 * 1024) {
        let framed = [format!("{:x}\r\n", chunk.len()).as_bytes(), chunk, b"\r\n"].concat();
        // The server may answer and close before the last chunk is sent.
        if stream.write_all(&framed).await.is_err() {
            break;
        }
    }
    let _ = stream.write_all(b"0\r\n\r\n").await;
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response).await;
    let response = String::from_utf8_lossy(&response);
    let status_line = response.lines().next().unwrap_or_default();
    assert!(status_line.contains(" 413 "), "{status_line}");

    assert_lfs_error(
        server.get_object(PRIVATE, Some("alice"), &oid).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(server.repo_config(PRIVATE).await.lfs_bytes, 0);

    let fits = vec![7u8; MAX as usize];
    let resp = server
        .put_object(PRIVATE, Some("alice"), &hex_sha256(&fits), fits)
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
}

/// Each download decrypts the whole object to `TMPDIR` and is open to
/// anonymous callers on a public repo: past `max_concurrent_downloads` in
/// flight the next one is told to come back, and the slot frees once a
/// body is dropped.
#[tokio::test]
async fn downloads_past_max_concurrent_downloads_get_a_503_with_retry_after() {
    let server = start_with(LfsSection {
        max_concurrent_downloads: 1,
        ..LfsSection::default()
    })
    .await;
    // Well past what the loopback socket buffers absorb, so the first
    // response is still streaming when the second request arrives.
    let bytes = vec![3u8; 16 << 20];
    let oid = hex_sha256(&bytes);
    let resp = server.put_object(PUBLIC, Some("alice"), &oid, bytes).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let held = server.get_object(PUBLIC, None, &oid).await;
    assert_eq!(held.status(), StatusCode::OK);
    let busy = server.get_object(PUBLIC, None, &oid).await;
    assert!(busy.headers().contains_key(header::RETRY_AFTER));
    assert_lfs_error(busy, StatusCode::SERVICE_UNAVAILABLE).await;

    drop(held);
    let mut freed = None;
    for _ in 0..50 {
        let resp = server.get_object(PUBLIC, None, &oid).await;
        if resp.status() == StatusCode::OK {
            freed = Some(resp);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        freed.expect("the slot never freed").bytes().await.unwrap().len(),
        16 << 20
    );
}

#[tokio::test]
async fn download_of_a_missing_object_is_a_404_lfs_error() {
    let server = start().await;
    assert_lfs_error(
        server.get_object(PRIVATE, Some("alice"), &"b".repeat(64)).await,
        StatusCode::NOT_FOUND,
    )
    .await;
}

#[tokio::test]
async fn create_lock_then_list_then_conflict_on_the_same_path() {
    let server = start().await;

    let resp = server.create_lock(PRIVATE, "alice", "a.psd").await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let created = json(resp).await;
    assert_eq!(created["lock"]["id"], "1");
    assert_eq!(created["lock"]["path"], "a.psd");
    assert_eq!(created["lock"]["owner"]["name"], "alice");

    let listed = json(server.list_locks(PRIVATE, Some("carol"), "").await).await;
    assert_eq!(listed["locks"].as_array().unwrap().len(), 1);
    assert_eq!(listed["locks"][0]["path"], "a.psd");

    // Same path, different owner -- rejected with the existing lock's info.
    let resp = server.create_lock(PRIVATE, "bob", "a.psd").await;
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(content_type(&resp), LFS_JSON);
    let conflict: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(conflict["lock"]["owner"]["name"], "alice");

    // Nor may the owner stack a second lock on it.
    assert_eq!(
        server.create_lock(PRIVATE, "alice", "a.psd").await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(lock_count(&server).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_creates_on_one_path_grant_exactly_one_lock() {
    let server = start().await;
    let attempts =
        ["alice", "bob", "alice", "bob", "alice", "bob"].map(|who| server.create_lock(PRIVATE, who, "art/a.psd"));
    let statuses: Vec<_> = futures::future::join_all(attempts)
        .await
        .iter()
        .map(reqwest::Response::status)
        .collect();
    assert_eq!(statuses.iter().filter(|s| **s == StatusCode::CREATED).count(), 1);
    assert!(
        statuses
            .iter()
            .all(|s| *s == StatusCode::CREATED || *s == StatusCode::CONFLICT)
    );
    assert_eq!(lock_count(&server).await, 1);

    // Unlocking frees the path for the next claim.
    let id = json(server.list_locks(PRIVATE, Some("alice"), "").await).await["locks"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let resp = server
        .post(
            PRIVATE,
            &format!("locks/{id}/unlock"),
            Some("alice"),
            r#"{"force":true}"#,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        server.create_lock(PRIVATE, "bob", "art/a.psd").await.status(),
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn list_locks_filters_by_path_and_id() {
    let server = start().await;
    json(server.create_lock(PRIVATE, "alice", "a.psd").await).await;
    json(server.create_lock(PRIVATE, "bob", "b.psd").await).await;

    let listed = json(server.list_locks(PRIVATE, Some("carol"), "?path=b.psd").await).await;
    assert_eq!(listed["locks"].as_array().unwrap().len(), 1);
    assert_eq!(listed["locks"][0]["path"], "b.psd");

    let listed = json(server.list_locks(PRIVATE, Some("carol"), "?id=1").await).await;
    assert_eq!(listed["locks"].as_array().unwrap().len(), 1);
    assert_eq!(listed["locks"][0]["path"], "a.psd");
}

#[tokio::test]
async fn list_locks_decodes_an_encoded_path_filter() {
    let server = start().await;
    json(server.create_lock(PRIVATE, "alice", "art/my file.psd").await).await;

    for query in ["?path=art%2Fmy%20file.psd", "?path=art%2Fmy+file.psd"] {
        let listed = json(server.list_locks(PRIVATE, Some("carol"), query).await).await;
        assert_eq!(listed["locks"].as_array().unwrap().len(), 1, "{query}");
        assert_eq!(listed["locks"][0]["path"], "art/my file.psd");
    }
}

#[tokio::test]
async fn verify_locks_splits_ours_and_theirs_by_the_authenticated_user() {
    let server = start().await;
    for repo in [PRIVATE, PUBLIC] {
        json(server.create_lock(repo, "alice", "a.psd").await).await;
        json(server.create_lock(repo, "bob", "b.psd").await).await;
    }

    let verified = json(
        server
            .post(PRIVATE, "locks/verify", Some("alice"), "{}")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(verified["ours"].as_array().unwrap().len(), 1);
    assert_eq!(verified["ours"][0]["path"], "a.psd");
    assert_eq!(verified["theirs"].as_array().unwrap().len(), 1);
    assert_eq!(verified["theirs"][0]["path"], "b.psd");

    // An anonymous caller (only possible on a public repo) owns nothing.
    let verified = json(server.post(PUBLIC, "locks/verify", None, "{}").send().await.unwrap()).await;
    assert_eq!(verified["ours"].as_array().unwrap().len(), 0);
    assert_eq!(verified["theirs"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn unlock_rejects_a_non_owner_without_force() {
    let server = start().await;
    json(server.create_lock(PRIVATE, "alice", "a.psd").await).await;

    assert_lfs_error(
        server.unlock(PRIVATE, Some("bob"), "1", "{}").await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(lock_count(&server).await, 1);

    // `force` lets a different pusher break it.
    let unlocked = json(server.unlock(PRIVATE, Some("bob"), "1", r#"{"force":true}"#).await).await;
    assert_eq!(unlocked["lock"]["owner"]["name"], "alice");
    assert_eq!(lock_count(&server).await, 0);
}

#[tokio::test]
async fn unlock_by_the_owner_needs_no_force() {
    let server = start().await;
    json(server.create_lock(PRIVATE, "alice", "a.psd").await).await;

    let resp = server.unlock(PRIVATE, Some("alice"), "1", "{}").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(lock_count(&server).await, 0);
}

#[tokio::test]
async fn unlock_of_a_nonexistent_lock_is_a_404_lfs_error() {
    let server = start().await;
    for id in ["999", "not-a-number"] {
        assert_lfs_error(
            server.unlock(PRIVATE, Some("alice"), id, "{}").await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
}

#[tokio::test]
async fn a_malformed_oid_or_an_oversize_body_is_the_clients_error() {
    let server = start().await;
    assert_lfs_error(
        server.get_object(PUBLIC, Some("alice"), "not-a-sha256").await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    // Mirrors `git::http::MAX_LFS_BATCH_BYTES`.
    let oversize = vec![b' '; 8 * 1024 * 1024 + 1];
    let resp = server
        .post(PUBLIC, "objects/batch", Some("alice"), oversize)
        .send()
        .await
        .unwrap();
    assert_lfs_error(resp, StatusCode::PAYLOAD_TOO_LARGE).await;
}

#[tokio::test]
async fn a_lock_that_fails_to_decrypt_fails_the_listing_instead_of_vanishing() {
    let server = start().await;
    json(server.create_lock(PRIVATE, "alice", "a.psd").await).await;
    let uid = server.ctx.resolve_repo(PRIVATE).await.unwrap().unwrap().uid;
    let key = gitquarry_core::storage::lfs_locks::lfs_locks_collection(&uid)
        .key("1")
        .unwrap();
    let backend = server.ctx.backend();
    let (_bytes, etag) = backend.get(&key).await.unwrap();
    let _ = backend
        .put_cas(&key, b"not a sealed object".to_vec(), etag.as_deref())
        .await
        .unwrap();

    let resp = server.list_locks(PRIVATE, Some("alice"), "").await;
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

async fn upload_offered(server: &Server, oid: &str, size: u64) -> bool {
    let parsed = json(server.batch(PRIVATE, Some("alice"), "upload", oid, size).await).await;
    parsed["objects"][0]["actions"]["upload"].is_object()
}

/// The S3 driver leaves an upload cut short at its key.
#[tokio::test]
async fn an_object_the_bucket_cut_short_is_asked_for_again_and_replaced() {
    let server = start().await;
    let bytes = vec![7; 1000];
    let oid = hex_sha256(&bytes);
    let resolved = server.ctx.resolve_repo(PRIVATE).await.unwrap().unwrap();
    let key = format!("repos/{}/lfs/{oid}", resolved.uid);
    let backend = server.ctx.backend();
    let dir = tempfile::tempdir().unwrap();
    let (plain, sealed) = (dir.path().join("plain"), dir.path().join("sealed"));
    std::fs::write(&plain, &bytes).unwrap();
    server.ctx.cipher.seal_stream(&key, &plain, &sealed).await.unwrap();
    std::fs::File::options()
        .write(true)
        .open(&sealed)
        .unwrap()
        .set_len(500)
        .unwrap();
    backend.put_stream(&key, &sealed).await.unwrap();

    assert!(upload_offered(&server, &oid, 1000).await);
    let put = server.put_object(PRIVATE, Some("alice"), &oid, bytes.clone()).await;
    assert_eq!(put.status(), StatusCode::OK);

    let got = server.get_object(PRIVATE, Some("carol"), &oid).await;
    assert_eq!(got.bytes().await.unwrap().as_ref(), bytes.as_slice());
    assert_eq!(server.repo_config(PRIVATE).await.lfs_bytes, 1000);
    assert!(!upload_offered(&server, &oid, 1000).await);
}

#[tokio::test]
async fn an_object_already_stored_whole_is_never_overwritten() {
    let server = start().await;
    let bytes = b"hello".to_vec();
    let oid = hex_sha256(&bytes);
    let resolved = server.ctx.resolve_repo(PRIVATE).await.unwrap().unwrap();
    let key = format!("repos/{}/lfs/{oid}", resolved.uid);
    server.put_object(PRIVATE, Some("alice"), &oid, bytes.clone()).await;
    let first = server.ctx.backend().get(&key).await.unwrap().1;

    let again = server.put_object(PRIVATE, Some("bob"), &oid, bytes).await;

    assert_eq!(again.status(), StatusCode::OK);
    assert_eq!(server.ctx.backend().get(&key).await.unwrap().1, first);
    assert_eq!(server.repo_config(PRIVATE).await.lfs_bytes, 5);
}

/// Sends the `method` request of `object`'s only action as git-lfs does: with
/// `authenticated` it adds nothing to the headers the action gives, otherwise
/// it looks for credentials, of which this client has `who`'s.
async fn follow(
    server: &Server,
    object: &serde_json::Value,
    method: reqwest::Method,
    who: Option<&str>,
    body: Vec<u8>,
) -> reqwest::Response {
    let name = if method == reqwest::Method::PUT {
        "upload"
    } else {
        "download"
    };
    let action = &object["actions"][name];
    let mut request = server
        .client
        .request(method, action["href"].as_str().unwrap())
        .body(body);
    for (name, value) in action["header"].as_object().into_iter().flatten() {
        request = request.header(name, value.as_str().unwrap());
    }
    let who = if object["authenticated"] == true { None } else { who };
    authed(request, who).send().await.unwrap()
}

#[tokio::test]
async fn the_actions_of_a_batch_work_for_a_client_that_adds_credentials_only_when_told_to() {
    let server = start().await;
    let bytes = b"hello".to_vec();
    let oid = hex_sha256(&bytes);
    for (repo, reader) in [(PRIVATE, Some("carol")), (PUBLIC, None)] {
        let offered = json(server.batch(repo, Some("alice"), "upload", &oid, 5).await).await;
        let put = follow(
            &server,
            &offered["objects"][0],
            reqwest::Method::PUT,
            Some("alice"),
            bytes.clone(),
        )
        .await;
        assert_eq!(put.status(), StatusCode::OK, "{repo}");

        let offered = json(server.batch(repo, reader, "download", &oid, 5).await).await;
        let got = follow(
            &server,
            &offered["objects"][0],
            reqwest::Method::GET,
            reader,
            Vec::new(),
        )
        .await;
        assert_eq!(got.status(), StatusCode::OK, "{repo}");
        assert_eq!(got.bytes().await.unwrap().as_ref(), bytes.as_slice());
    }
}

/// Without `authenticated` git-lfs may ask its user for credentials.
#[tokio::test]
async fn only_the_download_of_what_anyone_may_read_says_it_needs_no_credential() {
    let server = start().await;
    let bytes = b"hello".to_vec();
    let oid = hex_sha256(&bytes);
    let missing = "a".repeat(64);
    for repo in [PRIVATE, PUBLIC] {
        let put = server.put_object(repo, Some("alice"), &oid, bytes.clone()).await;
        assert_eq!(put.status(), StatusCode::OK);
    }
    for (repo, who, operation, oid, expected) in [
        (PUBLIC, None, "download", &oid, Some(true)),
        (PUBLIC, Some("carol"), "download", &oid, Some(true)),
        (PUBLIC, None, "download", &missing, None),
        (PUBLIC, Some("alice"), "upload", &missing, None),
        (PUBLIC, Some("alice"), "upload", &oid, None),
        (PRIVATE, Some("carol"), "download", &oid, None),
        (PRIVATE, Some("alice"), "upload", &missing, None),
    ] {
        let answer = json(server.batch(repo, who, operation, oid, 5).await).await;
        let object = &answer["objects"][0];
        assert_eq!(
            object["authenticated"].as_bool(),
            expected,
            "{repo} {who:?} {operation} {oid}"
        );
    }
}

#[tokio::test]
async fn an_archived_repo_offers_no_upload_and_still_gives_what_it_has() {
    let server = start().await;
    let bytes = b"hello".to_vec();
    let oid = hex_sha256(&bytes);
    let put = server.put_object(PRIVATE, Some("alice"), &oid, bytes).await;
    assert_eq!(put.status(), StatusCode::OK);
    let resolved = server.ctx.resolve_repo(PRIVATE).await.unwrap().unwrap();
    let (mut config, etag) = resolved.remote.get_repo_config().await.unwrap();
    config.archived = true;
    let _ = settings::put_repo_config(
        server.ctx.backend().as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &server.ctx.cipher,
    )
    .await
    .unwrap();

    let refused = server.batch(PRIVATE, Some("alice"), "upload", &"a".repeat(64), 5).await;
    let message = assert_lfs_error(refused, StatusCode::FORBIDDEN).await;
    assert!(message.contains("archived"), "{message}");

    let offered = json(server.batch(PRIVATE, Some("carol"), "download", &oid, 5).await).await;
    assert!(offered["objects"][0]["actions"]["download"].is_object());
}

/// Each proxy of a chain may add the scheme it was reached with, the one that
/// faced the client first.
#[tokio::test]
async fn batch_hrefs_have_one_scheme_whatever_the_proxies_send() {
    let server = start().await;
    let oid = "a".repeat(64);
    let body = format!(r#"{{"operation":"upload","objects":[{{"oid":"{oid}","size":5}}]}}"#);

    for (proto, scheme) in [
        ("https, http", "https"),
        ("http,https", "http"),
        ("HTTPS", "https"),
        ("https://evil.example/?", "http"),
        ("", "http"),
    ] {
        let resp = server
            .post(PRIVATE, "objects/batch", Some("alice"), body.clone())
            .header(header::HOST, "gitquarry.example")
            .header("x-forwarded-proto", proto)
            .send()
            .await
            .unwrap();
        assert_eq!(
            json(resp).await["objects"][0]["actions"]["upload"]["href"],
            format!("{scheme}://gitquarry.example/{PRIVATE}/info/lfs/objects/{oid}"),
            "{proto:?}"
        );
    }
}

/// A request line may name the host itself, as every HTTP/2 request does.
#[tokio::test]
async fn batch_hrefs_take_the_host_of_the_request_line_without_a_host_header() {
    let server = start().await;
    let oid = hex_sha256(b"hello");
    let resp = server.put_object(PUBLIC, Some("alice"), &oid, b"hello".to_vec()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = format!(r#"{{"operation":"download","objects":[{{"oid":"{oid}","size":5}}]}}"#);
    let mut stream = tokio::net::TcpStream::connect(server.addr).await.unwrap();
    let request = format!(
        "POST http://git.example.com:8080/{PUBLIC}/info/lfs/objects/batch HTTP/1.0\r\nContent-Type: {LFS_JSON}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(
        response.contains(&format!(
            "\"http://git.example.com:8080/{PUBLIC}/info/lfs/objects/{oid}\""
        )),
        "{response}"
    );
}

/// Breaking somebody else's lock takes `force`, and a push over it a warning.
#[tokio::test]
async fn whoever_takes_the_name_of_a_lock_s_owner_holds_no_lock() {
    let server = start().await;
    json(server.create_lock(PRIVATE, "alice", "a.psd").await).await;
    user::delete(&server.ctx, "alice").await.unwrap();
    create_user(&server.ctx, "alice", Permission::Developer).await;

    let verify = server.post(PRIVATE, "locks/verify", Some("alice"), "{}").send().await;
    let verified = json(verify.unwrap()).await;
    assert_eq!(verified["ours"].as_array().unwrap().len(), 0, "{verified}");
    assert_eq!(verified["theirs"][0]["path"], "a.psd", "{verified}");
    assert_lfs_error(
        server.unlock(PRIVATE, Some("alice"), "1", "{}").await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(lock_count(&server).await, 1);
    json(server.unlock(PRIVATE, Some("alice"), "1", r#"{"force":true}"#).await).await;
    assert_eq!(lock_count(&server).await, 0);
}
