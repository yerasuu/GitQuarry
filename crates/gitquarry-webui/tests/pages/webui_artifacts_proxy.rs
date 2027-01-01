//! The `/_packages/*` proxy, driven through `router()` against a stand-in
//! for `gitquarry-artifacts` on a real socket that records every request.
//!
//! Artifacts takes the caller and owner headers as core's word whenever the
//! internal token comes with them, so what matters is what core sends in
//! them, that a client's own copies never get through, and that nothing is
//! forwarded at all for a request core refuses.

use super::webui_api_late_body::late;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_core::app::{AppContext, ArtifactsLink};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Edit, EditOutcome, Lifetime, Widening};
use gitquarry_core::auth::domain::user as accounts;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, User};
use gitquarry_core::auth::token_permissions::{Permissions, Within};
use gitquarry_core::auth::username_lookups::MISSES_PER_MINUTE;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::counted::{Counted, damage};
use gitquarry_test_support::namespaces::group_of;
use gitquarry_test_support::{Page, Session, account, ctx, send, user};
use s3db::Entity;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const INTERNAL_TOKEN: &str = "core-to-artifacts-secret";

struct Received {
    method: String,
    uri: String,
    headers: HeaderMap,
    body: Bytes,
}

impl Received {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    /// The one value of `name`, which must not have been sent twice.
    fn only(&self, name: &str) -> Option<&str> {
        assert!(self.headers.get_all(name).iter().count() <= 1, "{name} sent twice");
        self.header(name)
    }
}

/// Records the request, then answers in two chunks so the relayed body is
/// a stream, with a header describing its own hop that must not come back.
async fn record(State(tx): State<UnboundedSender<Received>>, request: axum::extract::Request) -> Response {
    let (parts, body) = request.into_parts();
    // A body the proxy cut short is not a request artifacts would act on.
    let Ok(body) = axum::body::to_bytes(body, usize::MAX).await else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let _ = tx.send(Received {
        method: parts.method.to_string(),
        uri: parts.uri.to_string(),
        headers: parts.headers,
        body,
    });
    let path = parts.uri.path();
    if path.starts_with("/_packages/npm/pkg/") {
        let (content_type, body) = if path.ends_with(".tgz") {
            ("application/octet-stream", tarball())
        } else {
            ("application/json", packument())
        };
        let chunks: Vec<Result<Bytes, std::io::Error>> =
            body.chunks(8 << 10).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
        return (
            [("content-type", content_type)],
            Body::from_stream(futures::stream::iter(chunks)),
        )
            .into_response();
    }
    let chunks = futures::stream::iter([Ok::<_, std::io::Error>("from "), Ok("artifacts")]);
    (
        StatusCode::CREATED,
        [
            ("x-artifacts-marker", "relayed"),
            ("keep-alive", "timeout=5"),
            ("content-type", "application/octet-stream"),
        ],
        Body::from_stream(chunks),
    )
        .into_response()
}

fn packument() -> Vec<u8> {
    let versions: Vec<String> = (0..200).map(|i| format!(r#""1.0.{i}":{{"name":"pkg"}}"#)).collect();
    format!(r#"{{"name":"pkg","versions":{{{}}}}}"#, versions.join(",")).into_bytes()
}

fn tarball() -> Vec<u8> {
    (0..200_000u32).map(|i| (i % 251) as u8).collect()
}

async fn spawn_fake_artifacts() -> (String, UnboundedReceiver<Received>) {
    let (tx, rx) = unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(record).with_state(tx);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), rx)
}

/// A core wired to a fresh fake artifacts with `max_request_bytes`, and the
/// user `alice` who logs in with the test password.
async fn wired(
    root: &std::path::Path,
    max_request_bytes: u64,
) -> (Arc<AppContext>, axum::Router, UnboundedReceiver<Received>) {
    let (base_url, rx) = spawn_fake_artifacts().await;
    let ctx = AppContext {
        artifacts: Some(ArtifactsLink {
            base_url,
            internal_token: INTERNAL_TOKEN.to_string(),
            http: gitquarry_wire::ipc::streaming_loopback_client().unwrap(),
            max_request_bytes,
        }),
        ..ctx(root)
    };
    user(&ctx, "alice", false).await;
    let ctx = Arc::new(ctx);
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    (ctx, app, rx)
}

async fn alice(ctx: &AppContext) -> User {
    gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap()
        .0
        .unwrap()
}

/// An API token of alice's with `scopes`, naming a new repo `alice/proj`
/// when a repo-bound scope needs one, so at most once per test.
async fn token(ctx: &AppContext, scopes: &[ApiScope]) -> String {
    let alice = alice(ctx).await;
    let mut repos = BTreeMap::new();
    if scopes.iter().any(|scope| scope.is_repo_bound()) {
        let public = gitquarry_core::storage::entities::Visibility::Public;
        let repo = gitquarry_core::domain::repo::create(ctx, "alice/proj", None, None, None, public)
            .await
            .unwrap()
            .unwrap()
            .uid;
        repos.insert(repo, Permission::Owner);
    }
    let grant = ApiGrant {
        scopes: scopes.iter().copied().collect(),
        ..ApiGrant::default()
    };
    pat::create_api(ctx, &alice.uid, "npm", repos, grant, Lifetime::Default)
        .await
        .unwrap()
        .unwrap()
        .1
}

/// The uid and secret of a token of alice's with `packages:write` over `places`.
async fn token_over(ctx: &AppContext, places: &[&Uid]) -> (Uid, String) {
    let grant = ApiGrant::from(packages_in(places));
    let owner = alice(ctx).await.uid;
    let made = pat::create_api(ctx, &owner, "npm", BTreeMap::new(), grant, Lifetime::Default).await;
    let (token, secret) = made.unwrap().unwrap();
    (token.uid, secret)
}

fn packages_in(places: &[&Uid]) -> Permissions {
    Permissions {
        packages_in: Some(Within::Listed(places.iter().map(|uid| (*uid).clone()).collect())),
        ..Permissions::from(BTreeSet::from([ApiScope::PackagesWrite]))
    }
}

fn bearer(secret: &str) -> String {
    format!("Bearer {secret}")
}

fn code(page: &Page) -> String {
    let body: serde_json::Value =
        serde_json::from_str(&page.body).unwrap_or_else(|_| panic!("not JSON: {}", page.body));
    body["code"].as_str().unwrap_or_default().to_string()
}

/// The one request artifacts received for the call just made.
fn received(rx: &mut UnboundedReceiver<Received>) -> Received {
    let got = rx.try_recv().expect("artifacts received nothing");
    assert!(rx.try_recv().is_err(), "artifacts received more than one request");
    got
}

fn assert_nothing_forwarded(rx: &mut UnboundedReceiver<Received>, what: &str) {
    assert!(rx.try_recv().is_err(), "{what} reached artifacts");
}

#[tokio::test]
async fn without_artifacts_configured_package_routes_answer_503() {
    let dir = tempfile::tempdir().unwrap();
    let app = gitquarry_webui::webui::router(Arc::new(ctx(dir.path())));
    for (method, path) in [
        ("GET", "/_packages/alice/npm/left-pad"),
        ("PUT", "/_packages/alice/raw/tool/1.0.0/tool.bin"),
        ("GET", "/_packages/whatever"),
    ] {
        let request = Request::builder().method(method).uri(path).body(Body::empty()).unwrap();
        let page = send(&app, request).await;
        assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{method} {path}");
        assert_eq!(code(&page), "artifacts_unavailable");
    }
}

/// A publish streams its body through whole and a download streams back,
/// each signed and carrying the identity core settled on, the query
/// untouched and a scoped name still one segment.
#[tokio::test]
async fn a_publish_and_a_download_pass_through_with_core_s_identity() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path(), 8 << 20).await;
    let secret = token(&ctx, &[ApiScope::PackagesWrite]).await;
    let alice = alice(&ctx).await;

    // Over 2 MiB, the cap the buffering federation proxy puts on a body,
    // and sent as a stream with no length.
    let blob: Vec<u8> = (0..3 << 20).map(|i: u32| (i % 251) as u8).collect();
    let chunks: Vec<Result<Bytes, std::io::Error>> =
        blob.chunks(64 << 10).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
    let request = Request::put("/_packages/alice/raw/tool/1.0.0/tool.bin?note=a%2Bb")
        .header(header::AUTHORIZATION, bearer(&secret))
        .header("x-checksum-sha256", "abc")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from_stream(futures::stream::iter(chunks)))
        .unwrap();
    let page = send(&app, request).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(page.body, "from artifacts");
    assert_eq!(page.headers.get("x-artifacts-marker").unwrap(), "relayed");
    assert!(page.headers.get("keep-alive").is_none());

    let got = received(&mut rx);
    assert_eq!(got.method, "PUT");
    assert_eq!(got.uri, "/_packages/raw/tool/1.0.0/tool.bin?note=a%2Bb");
    assert_eq!(&got.body[..], &blob[..]);
    assert_eq!(got.only("x-internal-token"), Some(INTERNAL_TOKEN));
    assert_eq!(
        got.only(gitquarry_wire::WIRE_VERSION_HEADER),
        Some(gitquarry_wire::WIRE_PROTOCOL_VERSION.to_string().as_str())
    );
    assert_eq!(got.only("x-gitquarry-caller"), Some("alice"));
    assert_eq!(
        got.only("x-gitquarry-owner"),
        Some(format!("user:{}", alice.uid).as_str())
    );
    assert_eq!(got.only("x-gitquarry-namespace"), Some("alice"));
    assert_eq!(got.only("x-checksum-sha256"), Some("abc"));
    assert_eq!(got.only("content-type"), Some("application/octet-stream"));
    assert!(got.headers.get("x-gitquarry-npm-registry-url").is_none());
    assert!(got.headers.get("authorization").is_none());

    let request = Request::get("/_packages/alice/npm/@scope%2fpkg")
        .header(header::HOST, "packages.example:8080")
        .header(header::AUTHORIZATION, bearer(&secret))
        .body(Body::empty())
        .unwrap();
    let page = send(&app, request).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(page.body, "from artifacts");
    let got = received(&mut rx);
    assert_eq!(got.method, "GET");
    assert_eq!(got.uri, "/_packages/npm/@scope%2Fpkg");
    assert_eq!(
        got.only("x-gitquarry-npm-registry-url"),
        Some("http://packages.example:8080/_packages/alice/npm")
    );
    assert_eq!(got.only("x-gitquarry-namespace"), Some("alice"));
    assert!(got.body.is_empty());
}

/// Artifacts knows nothing of tokens or sessions, so core has to cut off a
/// publish whose credential was taken away while its file was on its way.
#[tokio::test]
async fn a_publish_is_judged_when_all_of_its_body_is_in() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Loss {
        Nothing,
        Token,
        Session,
        Account,
    }
    for (by_token, loss) in [
        (true, Loss::Nothing),
        (true, Loss::Token),
        (true, Loss::Account),
        (false, Loss::Nothing),
        (false, Loss::Session),
        (false, Loss::Account),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;
        let request = Request::put("/_packages/alice/raw/tool/1.0.0/tool.bin");
        let request = if by_token {
            let secret = token(&ctx, &[ApiScope::PackagesWrite]).await;
            request.header(header::AUTHORIZATION, bearer(&secret))
        } else {
            request.header(header::COOKIE, Session::login(&app, "alice").await.cookie)
        };
        let lose = async move {
            match loss {
                Loss::Nothing => {}
                Loss::Token => {
                    let owner = alice(&ctx).await.uid;
                    let tokens = access::list_tokens_for_owner(ctx.backend().as_ref(), &ctx.cipher, &owner)
                        .await
                        .unwrap();
                    pat::revoke(&ctx, &owner, tokens[0].uid.as_str(), false).await.unwrap();
                }
                Loss::Session => {
                    let _ = accounts::set_password(&ctx, "alice", Some("another long password"), Locale::En)
                        .await
                        .unwrap();
                }
                Loss::Account => accounts::delete(&ctx, "alice").await.unwrap(),
            }
        };

        let page = send(&app, request.body(late("bytes", lose)).unwrap()).await;

        if loss == Loss::Nothing {
            assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
            assert_eq!(&received(&mut rx).body[..], b"bytes");
        } else {
            assert_nothing_forwarded(&mut rx, "a publish by a credential taken away");
            assert_eq!(page.status, StatusCode::UNAUTHORIZED, "{loss:?}: {}", page.body);
        }
    }
}

#[tokio::test]
async fn a_logged_in_session_reads_with_the_user_s_own_identity() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;
    let session = Session::login(&app, "alice").await;

    let request = Request::get("/_packages/alice/npm/left-pad/-/left-pad-1.0.0.tgz")
        .header(header::HOST, "packages.example")
        .header(header::COOKIE, &session.cookie)
        .body(Body::empty())
        .unwrap();
    let page = send(&app, request).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let got = received(&mut rx);
    assert_eq!(got.uri, "/_packages/npm/left-pad/-/left-pad-1.0.0.tgz");
    assert_eq!(got.only("x-gitquarry-caller"), Some("alice"));
    assert_eq!(got.only("x-gitquarry-caller-uid"), Some(alice(&ctx).await.uid.as_str()));
    assert!(got.headers.get("x-gitquarry-caller-token").is_none());
    assert!(got.headers.get("cookie").is_none());
}

/// Every header a client could use to speak for core, or that describes
/// only the client's own hop, is dropped before core sets its own.
#[tokio::test]
async fn client_forged_identity_and_internal_headers_are_stripped() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;
    let secret = token(&ctx, &[ApiScope::PackagesRead]).await;
    let alice = alice(&ctx).await;

    let request = Request::get("/_packages/alice/npm/left-pad")
        .header(header::HOST, "packages.example")
        .header(header::AUTHORIZATION, bearer(&secret))
        .header(header::COOKIE, "web-session=sealed-abc")
        .header("x-gitquarry-caller", "mallory")
        .header("x-gitquarry-caller-uid", "forged")
        .header("x-gitquarry-caller-token", "forged")
        .header("x-gitquarry-owner", "group:forged")
        .header("x-gitquarry-namespace", "bob")
        .header("x-gitquarry-npm-registry-url", "https://evil.example/npm")
        .header("x-gitquarry-wire-version", "999")
        .header("x-gitquarry-future", "1")
        .header("x-internal-token", "forged-token")
        .header("x-forwarded-for", "198.51.100.1")
        .header("forwarded", "for=198.51.100.1")
        .header(header::CONNECTION, "x-hop-only")
        .header("x-hop-only", "1")
        .header("proxy-authorization", "Basic Zm9vOmJhcg==")
        .header("x-client-extra", "kept")
        .body(Body::empty())
        .unwrap();
    let page = send(&app, request).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);

    let got = received(&mut rx);
    let backend = ctx.backend();
    let held = gitquarry_core::auth::access::resolve_by_secret(backend.as_ref(), &ctx.cipher, &secret).await;
    assert_eq!(
        got.only("x-gitquarry-caller-token"),
        Some(held.unwrap().unwrap().uid.as_str())
    );
    assert_eq!(got.only("x-internal-token"), Some(INTERNAL_TOKEN));
    assert_eq!(
        got.only("x-gitquarry-wire-version"),
        Some(gitquarry_wire::WIRE_PROTOCOL_VERSION.to_string().as_str())
    );
    assert_eq!(got.only("x-gitquarry-caller"), Some("alice"));
    assert_eq!(got.only("x-gitquarry-caller-uid"), Some(alice.uid.as_str()));
    assert_eq!(
        got.only("x-gitquarry-owner"),
        Some(format!("user:{}", alice.uid).as_str())
    );
    assert_eq!(
        got.only("x-gitquarry-npm-registry-url"),
        Some("http://packages.example/_packages/alice/npm")
    );
    assert_eq!(got.only("x-gitquarry-namespace"), Some("alice"));
    assert_eq!(got.only("x-client-extra"), Some("kept"));
    for absent in [
        "authorization",
        "cookie",
        "x-gitquarry-future",
        "x-forwarded-for",
        "forwarded",
        "x-hop-only",
        "proxy-authorization",
    ] {
        assert!(got.headers.get(absent).is_none(), "{absent} was forwarded to artifacts");
    }
}

#[tokio::test]
async fn a_token_without_the_packages_scope_it_needs_is_403() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;
    let repo_only = token(&ctx, &[ApiScope::RepoAdmin, ApiScope::TrackerWrite]).await;
    let read_only = token(&ctx, &[ApiScope::PackagesRead]).await;

    let cases = [
        ("GET", "/_packages/alice/npm/left-pad", &repo_only),
        ("PUT", "/_packages/alice/raw/tool/1.0.0/tool.bin", &repo_only),
        ("PUT", "/_packages/alice/npm/left-pad", &read_only),
        ("PUT", "/_packages/alice/npm/left-pad/-rev/1-ab", &read_only),
        ("DELETE", "/_packages/alice/npm/left-pad/-rev/1-ab", &read_only),
        ("DELETE", "/_packages/nobody/npm/left-pad/-rev/1-ab", &read_only),
    ];
    for (method, path, secret) in cases {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, bearer(secret))
            .body(Body::from("x"))
            .unwrap();
        let page = send(&app, request).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{method} {path}: {}", page.body);
        assert_eq!(code(&page), "forbidden");
        assert_nothing_forwarded(&mut rx, path);
    }
}

#[tokio::test]
async fn an_unknown_namespace_is_404_and_a_bad_route_too() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;
    let secret = token(&ctx, &[ApiScope::PackagesWrite]).await;

    for path in [
        "/_packages/nobody/npm/left-pad",
        "/_packages/alice/pypi/left-pad",
        "/_packages/alice/npm/",
    ] {
        let request = Request::get(path)
            .header(header::AUTHORIZATION, bearer(&secret))
            .body(Body::empty())
            .unwrap();
        let page = send(&app, request).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{path}: {}", page.body);
        assert_eq!(code(&page), "not_found", "{path}");
        assert_nothing_forwarded(&mut rx, path);
    }
}

#[tokio::test]
async fn npm_unpublish_passes_through_and_no_other_delete_does() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;
    let secret = token(&ctx, &[ApiScope::PackagesWrite]).await;
    let call = async |method: &str, path: &str| {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "packages.example")
            .header(header::AUTHORIZATION, bearer(&secret))
            .body(Body::from("{}"))
            .unwrap();
        send(&app, request).await
    };

    for (method, path, upstream) in [
        ("PUT", "alice/npm/@alice%2fpad/-rev/1-ab", "npm/@alice%2Fpad/-rev/1-ab"),
        ("DELETE", "alice/npm/pad/-rev/1-ab", "npm/pad/-rev/1-ab"),
        (
            "DELETE",
            "alice/npm/pad/-/pad-1.0.0.tgz/-rev/1-ab",
            "npm/pad/-/pad-1.0.0.tgz/-rev/1-ab",
        ),
    ] {
        let page = call(method, &format!("/_packages/{path}")).await;
        assert_eq!(page.body, "from artifacts", "{method} {path}");
        let got = received(&mut rx);
        assert_eq!(
            (got.method.as_str(), got.uri.clone()),
            (method, format!("/_packages/{upstream}"))
        );
        assert_eq!(got.only("x-gitquarry-caller"), Some("alice"));
    }

    for path in [
        "alice/npm/pad",
        "alice/raw/tool/1.0.0/tool.bin",
        "alice/raw/tool/-rev/1",
    ] {
        let page = call("DELETE", &format!("/_packages/{path}")).await;
        assert_eq!(page.status, StatusCode::METHOD_NOT_ALLOWED, "{path}: {}", page.body);
        assert_nothing_forwarded(&mut rx, path);
    }

    let page = call("DELETE", "/_packages/nobody/npm/pad/-rev/1-ab").await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
    let body: serde_json::Value = serde_json::from_str(&page.body).unwrap();
    assert_eq!(body["message"], gitquarry_wire::artifacts::NO_SUCH_PACKAGE);
    assert_eq!(body["hint"], gitquarry_wire::artifacts::NO_SUCH_PACKAGE_HINT);
    assert_nothing_forwarded(&mut rx, "an unknown namespace");
}

/// The `url` parser under `reqwest` reads `\` as `/` in an http(s) path and
/// then resolves the dot segments, so `x\..\..\..\_internal\health` would be
/// `/_internal/health` at artifacts, behind core's internal token. Encoded
/// separators, dot segments, a second layer of encoding and control
/// characters are refused the same way, and a scoped npm name lets through
/// one `/` after its `@` and nothing more.
#[tokio::test]
async fn a_path_that_could_leave_the_format_prefix_is_400_and_never_reaches_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;
    let secret = token(&ctx, &[ApiScope::PackagesWrite]).await;

    for path in [
        r"/_packages/alice/npm/x\..\..\..\_internal\health",
        r"/_packages/alice/raw/x\..\..\..\_internal\health",
        "/_packages/alice/npm/x%5c..%5c..%5c..%5c_internal%5chealth",
        "/_packages/alice/raw/x%5C..%5C..%5C..%5C_internal%5Chealth",
        "/_packages/alice/npm/%2e%2e/%2e%2e/_internal/health",
        "/_packages/alice/raw/a/%2E%2E/b",
        "/_packages/alice/raw/../npm/x",
        "/_packages/alice/npm/./x",
        "/_packages/alice/raw/%252e%252e/%252e%252e/_internal/health",
        "/_packages/alice/npm/x%2f..%2f..%2f_internal%2fhealth",
        "/_packages/alice/raw/@scope%2fpkg/1.0.0/f.bin",
        "/_packages/alice/npm/pkg/-/x%2f..%2f..%2f_internal",
        "/_packages/alice/npm/@scope%2f..",
        "/_packages/alice/npm/@%2e%2e%2fx",
        "/_packages/alice/npm/@%2fpkg",
        "/_packages/alice/npm/@scope%2fa%2fb",
        "/_packages/alice/npm/@scope%2f%5c..",
        "/_packages/alice/npm/x//-/x.tgz",
        "/_packages/alice/npm/x/",
        "/_packages/alice/raw/a%00/1.0.0/f.bin",
        "/_packages/alice/npm/%ff",
        "/_packages/alice/npm/x%zz",
    ] {
        let request = Request::get(path)
            .header(header::AUTHORIZATION, bearer(&secret))
            .body(Body::empty())
            .unwrap();
        let page = send(&app, request).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{path}: {}", page.body);
        assert_eq!(code(&page), "invalid_parameter", "{path}");
        assert_nothing_forwarded(&mut rx, path);
    }
}

/// npm sends a scoped name as one segment, `@scope%2fname`, in packument,
/// publish and tarball URLs; artifacts' router captures it as one `{name}`.
#[tokio::test]
async fn npm_names_scoped_or_not_reach_artifacts_as_one_segment() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;
    let secret = token(&ctx, &[ApiScope::PackagesWrite]).await;

    for (method, sent, forwarded) in [
        ("GET", "/_packages/alice/npm/left-pad", "/_packages/npm/left-pad"),
        ("PUT", "/_packages/alice/npm/left-pad", "/_packages/npm/left-pad"),
        (
            "GET",
            "/_packages/alice/npm/left-pad/-/left-pad-1.3.0.tgz",
            "/_packages/npm/left-pad/-/left-pad-1.3.0.tgz",
        ),
        (
            "PUT",
            "/_packages/alice/npm/@scope%2Fpkg",
            "/_packages/npm/@scope%2Fpkg",
        ),
        (
            "HEAD",
            "/_packages/alice/npm/@scope%2fpkg/-/pkg-1.0.0.tgz",
            "/_packages/npm/@scope%2Fpkg/-/pkg-1.0.0.tgz",
        ),
        (
            "GET",
            "/_packages/alice/npm/@scope%2fpkg?write=true",
            "/_packages/npm/@scope%2Fpkg?write=true",
        ),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(sent)
            .header(header::HOST, "packages.example")
            .header(header::AUTHORIZATION, bearer(&secret))
            .body(Body::from(if method == "PUT" { "{}" } else { "" }))
            .unwrap();
        let page = send(&app, request).await;
        assert_eq!(page.status, StatusCode::CREATED, "{method} {sent}: {}", page.body);
        let got = received(&mut rx);
        assert_eq!(got.method, method);
        assert_eq!(got.uri, forwarded, "{method} {sent}");
    }
}

/// Anonymous reads of public packages wait for package visibility.
#[tokio::test]
async fn an_anonymous_or_badly_authenticated_request_is_401() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;

    for authorization in [
        None,
        Some("Bearer gqpat_0000000000000000000000000000000000000000"),
        Some("Basic YTpi"),
    ] {
        let mut request = Request::get("/_packages/alice/npm/left-pad");
        if let Some(value) = authorization {
            request = request.header(header::AUTHORIZATION, value);
        }
        let page = send(&app, request.body(Body::empty()).unwrap()).await;
        assert_eq!(
            page.status,
            StatusCode::UNAUTHORIZED,
            "{authorization:?}: {}",
            page.body
        );
        assert!(page.headers.get(header::WWW_AUTHENTICATE).is_some());
        assert_nothing_forwarded(&mut rx, "an anonymous request");
    }
}

#[tokio::test]
async fn a_body_over_the_cap_is_413_declared_or_streamed() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path(), 1024).await;
    let secret = token(&ctx, &[ApiScope::PackagesWrite]).await;
    let path = "/_packages/alice/raw/tool/1.0.0/tool.bin";

    let declared = Request::put(path)
        .header(header::AUTHORIZATION, bearer(&secret))
        .header(header::CONTENT_LENGTH, "2048")
        .body(Body::from(vec![0u8; 2048]))
        .unwrap();
    let page = send(&app, declared).await;
    assert_eq!(page.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", page.body);
    assert_eq!(code(&page), "request_too_large");
    assert_nothing_forwarded(&mut rx, "a body declared over the cap");

    let chunks = (0..4).map(|_| Ok::<_, std::io::Error>(Bytes::from(vec![0u8; 512])));
    let streamed = Request::put(path)
        .header(header::AUTHORIZATION, bearer(&secret))
        .body(Body::from_stream(futures::stream::iter(chunks)))
        .unwrap();
    let page = send(&app, streamed).await;
    assert_eq!(page.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", page.body);
    assert_eq!(code(&page), "request_too_large");

    let fits = Request::put(path)
        .header(header::AUTHORIZATION, bearer(&secret))
        .body(Body::from(vec![7u8; 1024]))
        .unwrap();
    assert_eq!(send(&app, fits).await.status, StatusCode::CREATED);
}

/// A nested group is one URL segment, its `/` written `%2F`, and goes to
/// artifacts as the group's uid.
#[tokio::test]
async fn a_nested_group_namespace_resolves_to_its_group() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;
    let secret = token(&ctx, &[ApiScope::PackagesRead]).await;
    let alice = alice(&ctx).await;
    let en = gitquarry_i18n::Locale::En;
    let create = gitquarry_core::auth::domain::group::create;
    let _ = create(&ctx, "team", None, alice.uid.clone(), None, en)
        .await
        .unwrap()
        .unwrap();
    let backend = ctx.backend();
    let get = |name| gitquarry_core::auth::access::get_group(backend.as_ref(), &ctx.cipher, name);
    let team = get("team").await.unwrap().0.unwrap();
    let _ = create(&ctx, "sub", None, alice.uid.clone(), Some(&team), en)
        .await
        .unwrap()
        .unwrap();
    let sub = get("team/sub").await.unwrap().0.unwrap();

    // A lowercase `%2f`, which still reaches artifacts in the one canonical
    // spelling a scope check compares against.
    let request = Request::get("/_packages/team%2fsub/raw/tool/1.0.0/tool.bin")
        .header(header::AUTHORIZATION, bearer(&secret))
        .body(Body::empty())
        .unwrap();
    let page = send(&app, request).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let got = received(&mut rx);
    assert_eq!(got.uri, "/_packages/raw/tool/1.0.0/tool.bin");
    assert_eq!(
        got.only("x-gitquarry-owner"),
        Some(format!("group:{}", sub.uid).as_str())
    );
    assert_eq!(got.only("x-gitquarry-namespace"), Some("team%2Fsub"));
}

/// A group the caller isn't in can't be told from a name nobody has, by the
/// answer or by whether it counts against the limit on unknown names.
#[tokio::test]
async fn a_group_the_caller_is_not_in_answers_like_an_unknown_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;
    let bob = gitquarry_test_support::account(&ctx, "bob", None).await;
    let _ = gitquarry_core::auth::domain::group::create(&ctx, "team", None, bob.uid, None, gitquarry_i18n::Locale::En)
        .await
        .unwrap()
        .unwrap();
    let secret = token(&ctx, &[ApiScope::PackagesRead]).await;
    let get = async |namespace: &str| {
        let request = Request::get(format!("/_packages/{namespace}/raw/tool/1.0.0/tool.bin"))
            .header(header::AUTHORIZATION, bearer(&secret))
            .body(Body::empty())
            .unwrap();
        send(&app, request).await
    };

    let unknown = get("nope").await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND, "{}", unknown.body);
    for _ in 1..MISSES_PER_MINUTE {
        let hidden = get("team").await;
        assert_eq!(hidden.status, unknown.status, "{}", hidden.body);
        assert_eq!(hidden.headers, unknown.headers);
        assert_eq!(hidden.body, unknown.body);
    }
    assert_eq!(get("team").await.status, StatusCode::TOO_MANY_REQUESTS);
    assert_nothing_forwarded(&mut rx, "a group the caller isn't in");
}

/// In any other, a token held to some namespaces gets the answer of a name nobody
/// has, its owner's own included, and artifacts hears nothing.
#[tokio::test]
async fn a_token_held_to_some_namespaces_reaches_packages_in_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;
    let owner = alice(&ctx).await.uid;
    let team = group_of(&ctx, &owner, "team", None).await;
    let web = group_of(&ctx, &owner, "web", Some(&team)).await;
    group_of(&ctx, &owner, "other", None).await;
    let (uid, secret) = token_over(&ctx, &[&team.uid]).await;
    let send_to = async |method: &str, namespace: &str, rest: &str| {
        let request = Request::builder()
            .method(method)
            .uri(format!("/_packages/{namespace}/{rest}"))
            .header(header::HOST, "packages.example")
            .header(header::AUTHORIZATION, bearer(&secret))
            .body(Body::from("bytes"))
            .unwrap();
        send(&app, request).await
    };
    let requests = [
        ("GET", "raw/tool/1.0.0/tool.bin"),
        ("PUT", "raw/tool/1.0.0/tool.bin"),
        ("GET", "npm/left-pad"),
        ("PUT", "npm/left-pad"),
        ("DELETE", "npm/left-pad/-rev/1-a"),
    ];
    for (method, rest) in requests {
        for (namespace, group) in [("team", &team), ("team%2Fweb", &web)] {
            let page = send_to(method, namespace, rest).await;
            assert_eq!(
                page.status,
                StatusCode::CREATED,
                "{method} {namespace}/{rest}: {}",
                page.body
            );
            let got = received(&mut rx);
            assert_eq!(
                got.only("x-gitquarry-owner"),
                Some(format!("group:{}", group.uid).as_str())
            );
            assert_eq!(got.only("x-gitquarry-caller-token"), Some(uid.as_str()));
        }
        // Not `other` here: those count against the limit on unknown names.
        let own = send_to(method, "alice", rest).await;
        let unknown = send_to(method, "nobody", rest).await;
        assert_eq!(own.status, StatusCode::NOT_FOUND, "{method} {rest}: {}", own.body);
        assert_eq!(
            (own.status, own.body),
            (unknown.status, unknown.body),
            "{method} {rest}"
        );
        assert_nothing_forwarded(&mut rx, "a namespace the token doesn't reach");
    }
    for _ in (0..MISSES_PER_MINUTE).skip(requests.len()) {
        let page = send_to("GET", "other", requests[0].1).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
    }
    let page = send_to("GET", "other", requests[0].1).await;
    assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS, "{}", page.body);
    assert_nothing_forwarded(&mut rx, "a namespace the token doesn't reach");
}

#[tokio::test]
async fn a_publish_by_a_token_moved_to_other_namespaces_meanwhile_is_cut_off() {
    for moved in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;
        let owner = alice(&ctx).await.uid;
        let team = group_of(&ctx, &owner, "team", None).await.uid;
        let (uid, secret) = token_over(&ctx, &[&owner, &team]).await;
        let change = async move {
            let to = if moved { &team } else { &owner };
            let edit = Edit {
                permissions: Some(packages_in(&[to])),
                ..Edit::default()
            };
            let edited = pat::edit(&ctx, &owner, uid.as_str(), &edit, Widening::Refused).await;
            assert!(matches!(edited.unwrap(), EditOutcome::Edited(_)));
        };
        let request = Request::put("/_packages/alice/raw/tool/1.0.0/tool.bin")
            .header(header::AUTHORIZATION, bearer(&secret))
            .body(late("bytes", change))
            .unwrap();

        let page = send(&app, request).await;

        if moved {
            assert_nothing_forwarded(&mut rx, "a publish by a token that lost the namespace");
            assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
        } else {
            assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
            assert_eq!(&received(&mut rx).body[..], b"bytes");
        }
    }
}

/// `CompressionLayer` polls a finished body once more; the relayed stream
/// has to survive that, or the connection drops with no reply (npm sends
/// `Accept-Encoding` on every request).
#[tokio::test]
async fn a_client_accepting_compression_gets_whole_bodies_over_a_real_connection() {
    use std::io::Read;

    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, _rx) = wired(dir.path(), 8 << 20).await;
    let secret = token(&ctx, &[ApiScope::PackagesRead]).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let service = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
        axum::serve(listener, service).await.unwrap()
    });
    let client = reqwest::Client::builder()
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .build()
        .unwrap();

    for (path, expected) in [("packument", packument()), ("-/pkg-1.0.0.tgz", tarball())] {
        for encoding in ["gzip", "br"] {
            let response = client
                .get(format!("http://{addr}/_packages/alice/npm/pkg/{path}"))
                .header(header::AUTHORIZATION, bearer(&secret))
                .header(header::ACCEPT_ENCODING, encoding)
                .send()
                .await
                .unwrap_or_else(|e| panic!("{path} with {encoding}: {e}"));
            assert_eq!(response.status(), StatusCode::OK, "{path} with {encoding}");
            let sent_encoding = response.headers().get(header::CONTENT_ENCODING).cloned();
            let raw = response
                .bytes()
                .await
                .unwrap_or_else(|e| panic!("{path} with {encoding}: {e}"));
            let mut body = Vec::new();
            match sent_encoding.as_ref().and_then(|v| v.to_str().ok()) {
                Some("gzip") => {
                    flate2::read::GzDecoder::new(&raw[..]).read_to_end(&mut body).unwrap();
                }
                Some("br") => {
                    brotli::Decompressor::new(&raw[..], 4096)
                        .read_to_end(&mut body)
                        .unwrap();
                }
                None => body = raw.to_vec(),
                Some(other) => panic!("unexpected content-encoding {other}"),
            }
            assert_eq!(body, expected, "{path} with {encoding}");
        }
    }
}

/// Nor can another account: by the answer, by what is read for it, damaged or not, or by
/// what artifacts hears (CWE-204, CWE-208).
#[tokio::test]
async fn another_account_answers_like_an_unknown_namespace_and_reads_as_much() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(&dir.path().join("source"), 1 << 20).await;
    let bob = account(&ctx, "bob", None).await.uid;
    account(&ctx, "carol", None).await;
    damage(&ctx, &User::COLLECTION.key("carol").unwrap()).await;
    group_of(&ctx, &bob, "team", None).await;
    let secret = token(&ctx, &[ApiScope::PackagesWrite]).await;
    let session = Session::login(&app, "alice").await;
    let credentials = [
        (header::AUTHORIZATION, bearer(&secret)),
        (header::COOKIE, session.cookie.clone()),
    ];

    for (method, rest) in [
        ("GET", "raw/tool/1.0.0/tool.bin"),
        ("PUT", "raw/tool/1.0.0/tool.bin"),
        ("GET", "npm/left-pad"),
        ("DELETE", "npm/left-pad/-rev/1-a"),
    ] {
        for (name, value) in &credentials {
            // From a server that has read nothing yet, and once more after that.
            let ask = async |namespace: &str| {
                let root = tempfile::tempdir_in(dir.path()).unwrap();
                let mut counted = Counted::over(&ctx, root.path()).await;
                Arc::get_mut(&mut counted.ctx).unwrap().artifacts = ctx.artifacts.clone();
                let app = gitquarry_webui::webui::router(Arc::clone(&counted.ctx));
                let mut answers = Vec::new();
                for _ in 0..2 {
                    counted.reset();
                    let request = Request::builder()
                        .method(method)
                        .uri(format!("/_packages/{namespace}/{rest}"))
                        .header(header::HOST, "packages.example")
                        .header(name, value)
                        .body(Body::from("bytes"))
                        .unwrap();
                    let page = send(&app, request).await;
                    answers.push((page.status, page.body, counted.reads().await));
                }
                answers
            };
            let unknown = ask("nope").await;
            assert_eq!(unknown[0].0, StatusCode::NOT_FOUND, "{}", unknown[0].1);
            for namespace in ["bob", "carol", "team"] {
                assert_eq!(ask(namespace).await, unknown, "{method} {namespace}/{rest}, {name}");
            }
            assert_nothing_forwarded(&mut rx, "a namespace of others");
        }
    }
}

/// Another's account counts against the limit as a name nobody has, or the limit would
/// tell them apart (CWE-204).
#[tokio::test]
async fn naming_many_namespaces_of_others_ends_in_one_answer_for_every_name() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;
    user(&ctx, "bob", false).await;
    let secret = token(&ctx, &[ApiScope::PackagesRead]).await;
    let get = async |namespace: &str| {
        let request = Request::get(format!("/_packages/{namespace}/raw/tool/1.0.0/tool.bin"))
            .header(header::AUTHORIZATION, bearer(&secret))
            .body(Body::empty())
            .unwrap();
        send(&app, request).await
    };
    for _ in 0..MISSES_PER_MINUTE {
        assert_eq!(get("bob").await.status, StatusCode::NOT_FOUND);
    }
    let missing = get("ghost").await;
    assert_eq!(missing.status, StatusCode::TOO_MANY_REQUESTS, "{}", missing.body);
    assert_eq!(code(&missing), "rate_limited");
    assert!(missing.headers.contains_key(header::RETRY_AFTER));
    let existing = get("bob").await;
    assert_eq!(existing.status, missing.status);
    assert_eq!(existing.body, missing.body);
    assert_nothing_forwarded(&mut rx, "a refused namespace");
    // The caller's own packages stay reachable.
    assert_eq!(get("alice").await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn the_npm_registry_url_has_the_scheme_that_faced_the_client() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;
    let secret = token(&ctx, &[ApiScope::PackagesRead]).await;

    for (proto, scheme) in [("https, http", "https"), ("http, https", "http"), ("HTTPS", "https")] {
        let request = Request::get("/_packages/alice/npm/left-pad")
            .header(header::HOST, "packages.example")
            .header("x-forwarded-proto", proto)
            .header(header::AUTHORIZATION, bearer(&secret))
            .body(Body::empty())
            .unwrap();
        let page = send(&app, request).await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        assert_eq!(
            received(&mut rx).only("x-gitquarry-npm-registry-url"),
            Some(format!("{scheme}://packages.example/_packages/alice/npm").as_str()),
            "{proto}"
        );
    }
}

/// As in HTTP/2, whose `:authority` is the URI's.
#[tokio::test]
async fn the_npm_registry_url_takes_the_uri_s_host_without_a_host_header() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path(), 1 << 20).await;
    let secret = token(&ctx, &[ApiScope::PackagesRead]).await;

    let request = Request::get("http://packages.example:8080/_packages/alice/npm/left-pad")
        .header(header::AUTHORIZATION, bearer(&secret))
        .body(Body::empty())
        .unwrap();
    let page = send(&app, request).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(
        received(&mut rx).only("x-gitquarry-npm-registry-url"),
        Some("http://packages.example:8080/_packages/alice/npm")
    );
}
