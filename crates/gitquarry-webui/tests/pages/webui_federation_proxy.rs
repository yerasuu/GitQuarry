//! The federation proxy, driven through `router()` against a stand-in for
//! `gitquarry-federation` that records every request it receives.
//!
//! Federation trusts whatever core sends it — `X-Internal-Token` is its only
//! gate, and `X-Gitquarry-User`/`-User-Uid`/`-Csrf` are taken at face value
//! — so what matters here is less what reaches it than what doesn't: a
//! client's own copies of those headers, its cookies, a path that climbs
//! out of `/_api/*`, or a mutation whose CSRF token core never checked.

use super::webui_api_late_body::late;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_core::app::{AppContext, FederationLink};
use gitquarry_core::auth::access;
use gitquarry_test_support::{PASSWORD, Page, Session, ctx, user};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const INTERNAL_TOKEN: &str = "core-to-federation-secret";
const CLIENT_IP: [u8; 4] = [203, 0, 113, 7];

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
}

async fn record(State(tx): State<UnboundedSender<Received>>, request: axum::extract::Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let _ = tx.send(Received {
        method: parts.method.to_string(),
        uri: parts.uri.to_string(),
        headers: parts.headers,
        body,
    });
    (
        StatusCode::CREATED,
        [("x-federation-marker", "relayed"), ("keep-alive", "timeout=5")],
        "from federation",
    )
        .into_response()
}

/// A federation listener on a real socket, and the requests it receives.
async fn spawn_fake_federation() -> (String, UnboundedReceiver<Received>) {
    let (tx, rx) = unbounded_channel();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(record).with_state(tx);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), rx)
}

fn federated(root: &std::path::Path, base_url: String) -> AppContext {
    AppContext {
        federation: Some(FederationLink {
            base_url,
            internal_token: INTERNAL_TOKEN.to_string(),
            http: gitquarry_wire::ipc::loopback_client().unwrap(),
            peer_transport: gitquarry_core::peer_guard::PeerTransport::SecureOnly,
        }),
        ..ctx(root)
    }
}

/// A core wired to a fresh fake federation.
async fn wired(root: &std::path::Path) -> (Arc<AppContext>, axum::Router, UnboundedReceiver<Received>) {
    let (url, rx) = spawn_fake_federation().await;
    let ctx = Arc::new(federated(root, url));
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    (ctx, app, rx)
}

/// Through the shared `send`, but from `CLIENT_IP` rather than its
/// loopback default, so the proxy's `X-Forwarded-For` is told apart from
/// anything a client claims.
async fn send(app: &axum::Router, mut request: Request<Body>) -> Page {
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((CLIENT_IP, 4242))));
    gitquarry_test_support::send(app, request).await
}

async fn get(app: &axum::Router, path: &str, cookie: Option<&str>) -> Page {
    let mut builder = Request::builder().uri(path);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    send(app, builder.body(Body::empty()).unwrap()).await
}

/// A raw form body, so a test can send a missing or wrong CSRF token that
/// `Session::post` would never produce.
async fn post_form(app: &axum::Router, path: &str, cookie: Option<&str>, body: &str) -> Page {
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    send(app, builder.body(Body::from(body.to_string())).unwrap()).await
}

/// The one request federation received for the call just made.
fn received(rx: &mut UnboundedReceiver<Received>) -> Received {
    let got = rx.try_recv().expect("federation received nothing");
    assert!(rx.try_recv().is_err(), "federation received more than one request");
    got
}

fn assert_nothing_forwarded(rx: &mut UnboundedReceiver<Received>, what: &str) {
    assert!(rx.try_recv().is_err(), "{what} reached federation");
}

fn assert_signed(got: &Received) {
    assert_eq!(got.header("x-internal-token"), Some(INTERNAL_TOKEN));
    assert_eq!(got.headers.get_all("x-internal-token").iter().count(), 1);
    assert_eq!(
        got.header(gitquarry_wire::WIRE_VERSION_HEADER),
        Some(gitquarry_wire::WIRE_PROTOCOL_VERSION.to_string().as_str())
    );
}

#[tokio::test]
async fn a_public_api_call_forwards_its_bearer_token_and_nothing_session_related() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, mut rx) = wired(dir.path()).await;
    let request = Request::builder()
        .uri("/_api/repos/team/project?ref=main")
        .header(header::AUTHORIZATION, "Bearer token_abc")
        .header(header::COOKIE, "web-session=sealed-abc")
        // A client asserting an identity federation would trust verbatim.
        .header("x-gitquarry-user", "mallory")
        .header("x-gitquarry-user-uid", "forged-uid")
        .header("x-gitquarry-csrf", "forged-csrf")
        .header("x-internal-token", "forged-token")
        .header("x-forwarded-for", "198.51.100.1")
        .header("x-client-extra", "1")
        .body(Body::empty())
        .unwrap();
    let response = send(&app, request).await;
    assert_eq!(response.status, StatusCode::CREATED);

    let got = received(&mut rx);
    assert_eq!(got.method, "GET");
    assert_eq!(got.uri, "/_api/repos/team/project?ref=main");
    assert_signed(&got);
    assert_eq!(got.header("authorization"), Some("Bearer token_abc"));
    // The address core saw, not whatever the client claimed.
    assert_eq!(got.header("x-forwarded-for"), Some("203.0.113.7"));
    assert_eq!(got.headers.get_all("x-forwarded-for").iter().count(), 1);
    for absent in [
        "cookie",
        "x-gitquarry-user",
        "x-gitquarry-user-uid",
        "x-gitquarry-csrf",
        "x-client-extra",
    ] {
        assert!(
            got.headers.get(absent).is_none(),
            "{absent} was forwarded to federation"
        );
    }
}

/// The client federation is told about for `request`, sent from `socket`.
async fn forwarded_client(trust_forwarded_for: bool, socket: SocketAddr, forwarded: Option<&str>) -> String {
    let dir = tempfile::tempdir().unwrap();
    let (url, mut rx) = spawn_fake_federation().await;
    let ctx = Arc::new(AppContext {
        trust_forwarded_for,
        ..federated(dir.path(), url)
    });
    let app = gitquarry_webui::webui::router(ctx);
    let mut request = Request::builder().uri("/_api/instance");
    if let Some(forwarded) = forwarded {
        request = request.header("x-forwarded-for", forwarded);
    }
    let mut request = request.body(Body::empty()).unwrap();
    request.extensions_mut().insert(ConnectInfo(socket));
    gitquarry_test_support::send(&app, request).await;
    let got = received(&mut rx);
    assert_eq!(got.headers.get_all("x-forwarded-for").iter().count(), 1);
    got.header("x-forwarded-for").unwrap().to_string()
}

/// Federation rate-limits public callers by the client core names, so that
/// name is the one core's own limits use (FED-P-005, FED-P-006): behind a
/// reverse proxy that `trust_forwarded_for` vouches for, the last hop it
/// appended, not the proxy's own address that every caller shares; and an
/// IPv6 client as its /64, which one host routinely holds whole.
#[tokio::test]
async fn federation_is_told_the_client_core_s_own_limits_count() {
    let proxy = SocketAddr::from(([10, 0, 0, 1], 4242));
    assert_eq!(
        forwarded_client(true, proxy, Some("198.51.100.1")).await,
        "198.51.100.1"
    );
    assert_eq!(
        forwarded_client(true, proxy, Some("192.0.2.9, 198.51.100.2")).await,
        "198.51.100.2"
    );
    assert_eq!(
        forwarded_client(true, proxy, Some("2001:db8:1:2::1")).await,
        "2001:db8:1:2::/64"
    );
    assert_eq!(forwarded_client(true, proxy, None).await, "10.0.0.1");
    // Without a proxy vouching for the header, a client's claim is ignored.
    assert_eq!(forwarded_client(false, proxy, Some("198.51.100.1")).await, "10.0.0.1");
    let v6: SocketAddr = "[2001:db8:1:2::77]:4242".parse().unwrap();
    assert_eq!(forwarded_client(false, v6, None).await, "2001:db8:1:2::/64");
}

/// Regression: a proxied `x-www-form-urlencoded` POST used to arrive at
/// federation with no `Content-Type` at all, and axum's `Form` extractor
/// there 415s without it.
#[tokio::test]
async fn a_public_api_post_forwards_body_and_content_type_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, mut rx) = wired(dir.path()).await;
    let response = post_form(&app, "/_api/pulls", None, "title=a%2Bb&body=x").await;
    assert_eq!(response.status, StatusCode::CREATED);
    let got = received(&mut rx);
    assert_eq!(got.method, "POST");
    assert_eq!(got.uri, "/_api/pulls");
    assert_eq!(got.header("content-type"), Some("application/x-www-form-urlencoded"));
    assert_eq!(&got.body[..], b"title=a%2Bb&body=x");
    assert!(got.headers.get("authorization").is_none());
}

/// Federation's status, headers and body come back as-is, minus the ones
/// describing its own hop.
#[tokio::test]
async fn federation_s_response_is_relayed_without_its_hop_by_hop_headers() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path()).await;
    // Otherwise the stripping below would pass vacuously: federation's own
    // listener really does send the header.
    let base_url = &ctx.federation.as_ref().unwrap().base_url;
    let direct = reqwest::get(format!("{base_url}/_api/instance")).await.unwrap();
    assert!(direct.headers().get("keep-alive").is_some());
    received(&mut rx);

    let response = get(&app, "/_api/instance", None).await;
    received(&mut rx);
    assert_eq!(response.status, StatusCode::CREATED);
    assert_eq!(response.headers["x-federation-marker"], "relayed");
    assert!(response.headers.get("keep-alive").is_none());
    assert!(response.headers.get(header::CONNECTION).is_none());
    assert_eq!(response.body, "from federation");
}

#[tokio::test]
async fn an_unreachable_federation_is_a_bad_gateway() {
    let dir = tempfile::tempdir().unwrap();
    // Port 1: nothing listens there, so the connect is refused outright.
    let app = gitquarry_webui::webui::router(Arc::new(federated(dir.path(), "http://127.0.0.1:1".to_string())));
    let response = get(&app, "/_api/instance", None).await;
    assert_eq!(response.status, StatusCode::BAD_GATEWAY);
    assert!(!response.body.contains("127.0.0.1"), "{}", response.body);
}

#[tokio::test]
async fn every_federation_route_is_unavailable_without_federation() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    for path in [
        "/_api/instance",
        "/_api/repos/team/project",
        "/_federation/gossip/peers",
    ] {
        let response = get(&app, path, None).await;
        assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE, "GET {path}");
    }
    // `/_peers` is admin-gated first, so it only reports that to an admin.
    user(&ctx, "alice", true).await;
    let session = Session::login(&app, "alice").await.cookie;
    let response = get(&app, "/_peers", Some(&session)).await;
    assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
}

/// `/_api/repos/{*name}` forwards a client-controlled path, and `reqwest`
/// resolves dot segments before sending — `../../_internal-out/peers` would
/// otherwise land on a federation route whose only gate is the internal
/// token core attaches.
#[tokio::test]
async fn a_path_that_climbs_out_of_the_api_surface_never_reaches_federation() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, mut rx) = wired(dir.path()).await;
    for path in [
        "/_api/repos/../../_internal-out/peers",
        "/_api/repos/%2e%2e/%2e%2e/_peers",
        "/_api/repos/%2E%2E/_peers",
        "/_api/repos/.%2e/_peers",
        "/_api/repos/./_peers",
    ] {
        let response = get(&app, path, None).await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "GET {path}");
        assert_nothing_forwarded(&mut rx, path);
    }
}

/// The `url` parser under `reqwest` reads `\` as `/` in an http(s) path and
/// then resolves the dot segments, so `x\..\..\..\_internal-out\peers` is
/// one segment to a `/` split and `/_internal-out/peers` at federation.
/// Encoded separators, control characters and a second layer of encoding
/// are refused the same way.
#[tokio::test]
async fn a_path_that_climbs_out_through_a_backslash_or_an_encoding_never_reaches_federation() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, mut rx) = wired(dir.path()).await;
    for path in [
        r"/_api/repos/x\..\..\..\_internal-out\peers",
        r"/_api/repos/x\%2e%2e\%2E%2E\_internal-out\peers",
        "/_api/repos/x%5c..%5c..%5c..%5c_internal-out%5cpeers",
        "/_api/repos/x%5C..%5C..%5C..%5C_internal-out%5Cpeers",
        "/_api/repos/x%2f..%2f..%2f..%2f_internal-out%2fpeers",
        "/_api/repos/x%2F..%2F..%2F..%2F_internal-out%2Fpeers",
        "/_api/repos/%252e%252e/%252e%252e/_internal-out/peers",
        "/_api/repos/%252E%252E/_peers",
        "/_api/repos/.%2E/_peers",
        "/_api/repos/%2e./_peers",
        "/_api/repos/x%00/peers",
        "/_api/repos/.%09./_peers",
        "/_api/repos/x//peers",
        "/_api/repos/x%zz",
        "/_api/repos/%ff",
    ] {
        let response = get(&app, path, None).await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "GET {path}");
        assert_nothing_forwarded(&mut rx, path);
    }
}

/// `..;` is a dot segment only to servlet containers; to `url` and to axum
/// it is a literal name, so it reaches federation still under `/_api/repos/`.
#[tokio::test]
async fn a_semicolon_dot_segment_stays_a_literal_name_under_the_api_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, mut rx) = wired(dir.path()).await;
    let path = "/_api/repos/..;/..;/_internal-out/peers";
    let response = get(&app, path, None).await;
    assert_eq!(response.status, StatusCode::CREATED);
    assert_eq!(received(&mut rx).uri, path);
}

#[tokio::test]
async fn a_nested_repo_name_keeps_its_segments_and_its_decoded_value() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, mut rx) = wired(dir.path()).await;
    for (sent, forwarded) in [
        ("/_api/repos/team/sub/project.git", "/_api/repos/team/sub/project.git"),
        (
            "/_api/repos/team/my%2Drepo~1?ref=main",
            "/_api/repos/team/my-repo~1?ref=main",
        ),
        ("/_federation/gossip/peers", "/_federation/gossip/peers"),
    ] {
        let response = get(&app, sent, None).await;
        assert_eq!(response.status, StatusCode::CREATED, "GET {sent}");
        let got = received(&mut rx);
        assert_signed(&got);
        assert_eq!(got.uri, forwarded);
    }
}

/// `/_remote/{peer}/{*repo}` looks the peer up at federation's
/// `/_internal-out/peer/{name}`, a route whose only gate is the internal
/// token. axum decodes the `{peer}` capture, so `..%2F` arrives as `../`.
#[tokio::test]
async fn a_remote_peer_name_cannot_leave_the_peer_lookup_route() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, mut rx) = wired(dir.path()).await;
    for peer in [
        "..%2F..%2F_internal-out%2Fpeer-repos",
        "%2E%2E",
        ".",
        r"a\..\..\peer-repos",
        "a%5C..%5C..%5Cpeer-repos",
        "a%00",
    ] {
        let path = format!("/_remote/{peer}/project");
        let response = get(&app, &path, None).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "GET {path}");
        assert_nothing_forwarded(&mut rx, &path);
    }
}

#[tokio::test]
async fn a_remote_peer_name_is_looked_up_as_one_segment() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, mut rx) = wired(dir.path()).await;
    for (peer, forwarded) in [
        ("peer-one", "/_internal-out/peer/peer-one"),
        ("peer%3Fx%3D1", "/_internal-out/peer/peer%3Fx=1"),
    ] {
        let path = format!("/_remote/{peer}/project");
        let response = get(&app, &path, None).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "GET {path}");
        let got = received(&mut rx);
        assert_signed(&got);
        assert_eq!(got.uri, forwarded);
    }
}

#[tokio::test]
async fn ordinary_api_paths_are_forwarded_verbatim() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, mut rx) = wired(dir.path()).await;
    // A repo name may contain dots, just never a bare `..` segment, and the
    // query half is federation's own business — only the path can traverse.
    for path in ["/_api/repos/team/my.repo.name", "/_api/repos/team/project?path=../etc"] {
        let response = get(&app, path, None).await;
        assert_eq!(response.status, StatusCode::CREATED, "GET {path}");
        assert_eq!(received(&mut rx).uri, path);
    }
}

#[tokio::test]
async fn peers_is_gated_before_anything_is_forwarded() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path()).await;
    user(&ctx, "bob", false).await;

    let response = get(&app, "/_peers", None).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.location(), "/_login?return_to=/_peers");
    assert_nothing_forwarded(&mut rx, "an anonymous /_peers");

    let session = Session::login(&app, "bob").await.cookie;
    let response = get(&app, "/_peers", Some(&session)).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_nothing_forwarded(&mut rx, "a non-admin's /_peers");
}

/// Before any login method exists no session can, so the only credential
/// that opens an admin page is the bootstrap grant — `/_peers` included.
#[tokio::test]
async fn a_fresh_instance_keeps_peers_closed_without_the_bootstrap_grant() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, mut rx) = wired(dir.path()).await;

    let response = get(&app, "/_peers", None).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert_nothing_forwarded(&mut rx, "an anonymous /_peers on a fresh instance");
}

#[tokio::test]
async fn a_federation_moderator_reaches_peers_without_being_admin() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path()).await;
    user(&ctx, "carol", false).await;
    let _ = gitquarry_core::auth::domain::user::toggle_federation_moderator(&ctx, "carol", gitquarry_i18n::Locale::En)
        .await
        .unwrap();
    let session = Session::login(&app, "carol").await.cookie;
    let response = get(&app, "/_peers", Some(&session)).await;
    assert_eq!(response.status, StatusCode::CREATED);
    assert_eq!(received(&mut rx).header("x-gitquarry-user"), Some("carol"));
}

/// What federation needs to render `/_peers` for this session: who it is,
/// and the token core's own CSRF check will accept back — never the session
/// cookie behind it.
#[tokio::test]
async fn peers_asserts_the_session_s_user_and_csrf_token_to_federation() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path()).await;
    user(&ctx, "alice", true).await;
    let Session { cookie: session, csrf } = Session::login(&app, "alice").await;
    let request = Request::builder()
        .uri("/_peers")
        .header(header::COOKIE, format!("{}; locale=es", session))
        .header("x-gitquarry-locale", "xx")
        .header("x-gitquarry-user", "mallory")
        .body(Body::empty())
        .unwrap();
    let response = send(&app, request).await;
    assert_eq!(response.status, StatusCode::CREATED);

    let got = received(&mut rx);
    assert_eq!(got.method, "GET");
    assert_eq!(got.uri, "/_peers");
    // The language core resolved, never the client's own claim.
    assert_eq!(got.header("x-gitquarry-locale"), Some("es"));
    assert_eq!(got.headers.get_all("x-gitquarry-locale").iter().count(), 1);
    assert_signed(&got);
    assert_eq!(got.header("x-gitquarry-user"), Some("alice"));
    assert_eq!(got.headers.get_all("x-gitquarry-user").iter().count(), 1);
    assert_eq!(got.header("x-gitquarry-csrf"), Some(csrf.as_str()));
    let session_value = session.strip_prefix("web-session=").unwrap();
    assert_ne!(csrf, session_value);
    assert!(got.headers.get("cookie").is_none());
    assert!(got.headers.get("x-gitquarry-user-uid").is_none());
}

/// Federation renders the token but never validates it — it has no session
/// to validate against — so core has to, before the mutation leaves.
#[tokio::test]
async fn a_peers_mutation_is_forwarded_only_with_this_session_s_csrf_token() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path()).await;
    user(&ctx, "alice", true).await;
    let Session { cookie: session, csrf } = Session::login(&app, "alice").await;
    let session_value = session.strip_prefix("web-session=").unwrap();

    for body in [
        "action=ban_peer&name=evil".to_string(),
        "action=ban_peer&name=evil&csrf=wrong".to_string(),
        format!("action=ban_peer&name=evil&csrf={}", url_encode(session_value)),
    ] {
        let response = post_form(&app, "/_peers", Some(&session), &body).await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST, "{body}");
        assert_nothing_forwarded(&mut rx, &body);
    }

    let body = format!("action=ban_peer&csrf={csrf}&name=evil");
    let response = post_form(&app, "/_peers", Some(&session), &body).await;
    assert_eq!(response.status, StatusCode::CREATED);
    let got = received(&mut rx);
    assert_eq!(got.method, "POST");
    assert_eq!(
        &got.body[..],
        body.as_bytes(),
        "the form must ride through byte-for-byte"
    );
    assert_eq!(got.header("content-type"), Some("application/x-www-form-urlencoded"));
}

/// Federation takes core's word for who asks, so core has to ask itself once
/// the form is in.
#[tokio::test]
async fn a_form_for_federation_is_judged_when_all_of_it_is_in() {
    for path in ["/_peers", "/_account/tokens"] {
        for closed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (ctx, app, mut rx) = wired(dir.path()).await;
            user(&ctx, "alice", true).await;
            let Session { cookie, csrf } = Session::login(&app, "alice").await;
            let form = form_urlencoded::Serializer::new(String::new())
                .extend_pairs([("action", "create"), ("csrf", &csrf), ("reauth", PASSWORD)])
                .finish();
            let close_sessions = async move {
                if closed {
                    let locale = gitquarry_i18n::Locale::En;
                    let _ =
                        gitquarry_core::auth::domain::user::set_password(&ctx, "alice", Some("another one"), locale)
                            .await
                            .unwrap();
                }
            };
            let request = Request::post(path)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(late(form, close_sessions))
                .unwrap();

            let page = send(&app, request).await;

            if closed {
                assert_nothing_forwarded(&mut rx, path);
                assert!(page.location().starts_with("/_login"), "{path}: {}", page.status);
            } else {
                assert_eq!(page.status, StatusCode::CREATED, "{path}: {}", page.body);
                assert_eq!(received(&mut rx).header("x-gitquarry-user"), Some("alice"));
            }
        }
    }
}

/// Federation's credential storage is keyed by uid, so `/_account/tokens`
/// also asserts that — always the session's own, never a client's claim.
#[tokio::test]
async fn account_tokens_asserts_the_session_s_own_uid() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path()).await;
    user(&ctx, "bob", false).await;
    let uid = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, "bob")
        .await
        .unwrap()
        .0
        .unwrap()
        .uid
        .to_string();

    let response = get(&app, "/_account/tokens", None).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_nothing_forwarded(&mut rx, "an anonymous /_account/tokens");

    let Session { cookie: session, csrf } = Session::login(&app, "bob").await;
    let request = Request::builder()
        .uri("/_account/tokens")
        .header(header::COOKIE, format!("{session}; locale=es"))
        .header("x-gitquarry-user-uid", "someone-elses-uid")
        .header("x-gitquarry-locale", "xx")
        .body(Body::empty())
        .unwrap();
    let response = send(&app, request).await;
    assert_eq!(response.status, StatusCode::CREATED);
    let got = received(&mut rx);
    assert_eq!(got.uri, "/_account/tokens");
    assert_signed(&got);
    assert_eq!(got.header("x-gitquarry-user"), Some("bob"));
    assert_eq!(got.header("x-gitquarry-user-uid"), Some(uid.as_str()));
    assert_eq!(got.headers.get_all("x-gitquarry-user-uid").iter().count(), 1);
    assert_eq!(got.header("x-gitquarry-csrf"), Some(csrf.as_str()));
    // The language core resolved, never the client's own claim.
    assert_eq!(got.header("x-gitquarry-locale"), Some("es"));
    assert_eq!(got.headers.get_all("x-gitquarry-locale").iter().count(), 1);

    let response = post_form(&app, "/_account/tokens", Some(&session), "action=revoke&id=1").await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_nothing_forwarded(&mut rx, "a tokens mutation without csrf");
    let body = format!("action=revoke&id=1&csrf={csrf}");
    let response = post_form(&app, "/_account/tokens", Some(&session), &body).await;
    assert_eq!(response.status, StatusCode::CREATED);
    assert_eq!(&received(&mut rx).body[..], body.as_bytes());
}

/// Federation can't ask who is there, and a token outlives the session.
#[tokio::test]
async fn a_federation_token_is_created_only_once_its_owner_confirms() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path()).await;
    user(&ctx, "bob", false).await;
    let bob = Session::login(&app, "bob").await;

    let create = [("action", "create"), ("label", "peer A"), ("repos", "bob/demo")];
    for refused in [
        &create[..],
        &[&create[..], &[("reauth", "guess")]].concat(),
        &[&[("action", "revoke")], &create[..]].concat(),
    ] {
        let page = bob.post(&app, "/_account/tokens", refused).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{refused:?}: {}", page.body);
        assert_eq!(page.location(), "/_account/tokens");
        page.cookie("gq_flash");
        // Only asked to show the form again, which this stand-in can't.
        let got = received(&mut rx);
        let form: Vec<_> = form_urlencoded::parse(&got.body).collect();
        let actions: Vec<_> = form.iter().filter(|(key, _)| key == "action").collect();
        assert_eq!(actions, [&("action".into(), "redisplay".into())], "{form:?}");
        assert!(form.iter().all(|(key, _)| key != "reauth"), "{form:?}");
        assert_nothing_forwarded(&mut rx, "an unconfirmed token");
    }

    let confirmed = [&create[..], &[("reauth", PASSWORD)]].concat();
    let page = bob.post(&app, "/_account/tokens", &confirmed).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let got = received(&mut rx);
    let form: Vec<_> = form_urlencoded::parse(&got.body).collect();
    assert!(
        create
            .iter()
            .all(|(key, value)| form.contains(&((*key).into(), (*value).into()))),
        "{form:?}"
    );
    assert!(
        form.iter().all(|(key, _)| key != "reauth"),
        "the password reached federation"
    );
}

/// Federation can't ask who is there, and what a peer is let do outlives the
/// session. Only cutting one off asks nothing.
#[tokio::test]
async fn what_may_give_a_peer_access_is_done_only_once_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path()).await;
    user(&ctx, "alice", true).await;
    let alice = Session::login(&app, "alice").await;
    let form = |got: &Received| -> Vec<(String, String)> {
        form_urlencoded::parse(&got.body)
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect()
    };

    for action in [
        "add_peer",
        "set_access_level",
        "unban_peer",
        "request_sister",
        "end_sister",
        "delete_peer",
        "set_rate_limit",
        "of_a_later_release",
    ] {
        let sent = [("action", action), ("name", "acme"), ("access_level", "full")];
        for refused in [
            &sent[..],
            &[&sent[..], &[("reauth", "guess")]].concat(),
            &[&[("action", "ban_peer")], &sent[..]].concat(),
        ] {
            let page = alice.post(&app, "/_peers", refused).await;
            assert_eq!(page.status, StatusCode::SEE_OTHER, "{refused:?}: {}", page.body);
            assert_eq!(page.location(), "/_peers");
            page.cookie("gq_flash");
            // Only asked to show the form again, which this stand-in can't.
            let got = form(&received(&mut rx));
            let expected = [
                ("action", "redisplay"),
                ("of", action),
                ("name", "acme"),
                ("access_level", "full"),
            ];
            assert_eq!(got, expected.map(|(key, value)| (key.to_string(), value.to_string())));
        }

        let confirmed = [&sent[..], &[("reauth", PASSWORD)]].concat();
        let page = alice.post(&app, "/_peers", &confirmed).await;
        assert_eq!(page.status, StatusCode::CREATED, "{action}: {}", page.body);
        let got = form(&received(&mut rx));
        assert!(got.contains(&("action".to_string(), action.to_string())), "{got:?}");
        assert!(
            got.iter().all(|(key, _)| key != "reauth"),
            "the password reached federation"
        );
    }
    let ban = [("action", "ban_peer"), ("name", "acme")];
    let page = alice.post(&app, "/_peers", &ban).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    received(&mut rx);
}

/// Its pages have no place to confirm who is there, so core would refuse every
/// action on them without a way to go on.
#[tokio::test]
async fn a_module_of_the_last_release_is_refused_with_the_reason() {
    const ITS_WIRE_VERSION: &str = "2";
    let module = axum::Router::new().fallback(|headers: HeaderMap| async move {
        let sent = headers.get(gitquarry_wire::WIRE_VERSION_HEADER);
        if sent.is_some_and(|sent| sent == ITS_WIRE_VERSION) {
            axum::response::Html("<form>its page</form>").into_response()
        } else {
            gitquarry_wire::ipc::json_error(StatusCode::CONFLICT, "wire protocol version mismatch")
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, module).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(federated(dir.path(), url));
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    user(&ctx, "alice", true).await;
    let alice = Session::login(&app, "alice").await;

    let ban = [("action", "ban_peer"), ("name", "acme")];
    for page in [
        alice.get(&app, "/_peers").await,
        alice.get(&app, "/_account/tokens").await,
        alice.post(&app, "/_peers", &ban).await,
    ] {
        assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{}", page.body);
        for text in ["<html", "of different releases", "Install the same release of both"] {
            assert!(page.body.contains(text), "{text}: {}", page.body);
        }
        assert!(!page.body.contains("its page"), "{}", page.body);
    }
    for (method, path) in [
        ("GET", "/_api/repos"),
        ("GET", "/_api/repos/acme/site"),
        ("POST", "/_api/pulls/comment"),
        ("GET", "/_federation/gossip/peers"),
        ("POST", "/_federation/sister/end"),
    ] {
        let request = Request::builder().method(method).uri(path).body(Body::empty()).unwrap();
        let answer = send(&app, request).await;
        assert_eq!(
            answer.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{path}: {}",
            answer.body
        );
        let body: serde_json::Value = serde_json::from_str(&answer.body).unwrap();
        let error = body["error"].as_str().unwrap();
        assert!(error.contains("of different releases"), "{path}: {error}");
    }
    assert!(audited(&ctx).await.is_empty(), "nothing was done");
}

#[tokio::test]
async fn the_forms_of_a_peer_ask_who_is_there_and_come_back_with_what_was_typed() {
    let federation = axum::Router::new().fallback(|body: String| async move {
        let (block, inline) = (gitquarry_wire::IDENTITY_SLOT, gitquarry_wire::IDENTITY_SLOT_INLINE);
        axum::response::Html(format!(
            "<form>{block}</form><form>{inline}</form><form>{inline}</form><pre>{body}</pre>"
        ))
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, federation).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(federated(dir.path(), url));
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    user(&ctx, "alice", true).await;
    let alice = Session::login(&app, "alice").await;

    let shown = alice.get(&app, "/_peers").await;
    let form = [("action", "add_peer"), ("name", "acme"), ("reauth", "guess")];
    let refused = alice.post(&app, "/_peers", &form).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    for page in [&shown, &refused] {
        assert_eq!(page.body.matches(r#"name="reauth""#).count(), 3, "{}", page.body);
        assert!(!page.body.contains("<!--gitquarry:"), "{}", page.body);
    }
    for text in ["flash-err", "action=redisplay&of=add_peer&name=acme"] {
        assert!(refused.body.contains(text), "{text}: {}", refused.body);
    }
    assert!(!refused.body.contains("guess"), "{}", refused.body);
}

#[tokio::test]
async fn a_token_whose_owner_is_not_confirmed_comes_back_with_what_was_typed() {
    let federation = axum::Router::new().fallback(|body: String| async move {
        axum::response::Html(format!(
            "<form>{}<pre>{body}</pre></form>",
            gitquarry_wire::IDENTITY_SLOT
        ))
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, federation).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(federated(dir.path(), url));
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    user(&ctx, "bob", false).await;
    let bob = Session::login(&app, "bob").await;

    let form = [("action", "create"), ("label", "peer A"), ("reauth", "guess")];
    let page = bob.post(&app, "/_account/tokens", &form).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    for text in ["flash-err", "action=redisplay&label=peer+A", r#"name="reauth""#] {
        assert!(page.body.contains(text), "{text}: {}", page.body);
    }
    assert!(!page.body.contains("guess"), "{}", page.body);
}

#[tokio::test]
async fn the_form_of_a_federation_token_asks_who_is_there() {
    let form = format!("<form>{}</form>", gitquarry_wire::IDENTITY_SLOT);
    let federation = axum::Router::new().fallback(move || std::future::ready(axum::response::Html(form)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, federation).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(federated(dir.path(), url));
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    user(&ctx, "alice", false).await;
    let alice = Session::login(&app, "alice").await;

    let page = alice.get(&app, "/_account/tokens").await;
    assert!(page.body.contains(r#"name="reauth""#), "{}", page.body);
    assert!(!page.body.contains(gitquarry_wire::IDENTITY_SLOT), "{}", page.body);
}

#[tokio::test]
async fn a_remote_comment_is_csrf_checked_here_and_re_encoded_without_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = answering(dir.path(), StatusCode::OK, COMMENTED).await;
    user(&ctx, "bob", false).await;
    let uid = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, "bob")
        .await
        .unwrap()
        .0
        .unwrap()
        .uid
        .to_string();
    // The line break as a browser submits it.
    let form = "peer=instance-b&repo=acme%2Fdemo&number=7&body=hi%0D%0Athere";

    let response = post_form(&app, "/_remote_pulls/comment", None, form).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_nothing_forwarded(&mut rx, "an anonymous comment");

    let Session { cookie: session, csrf } = Session::login(&app, "bob").await;
    let response = post_form(
        &app,
        "/_remote_pulls/comment",
        Some(&session),
        &format!("{form}&csrf=wrong"),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_nothing_forwarded(&mut rx, "a comment with a bad csrf token");

    let response = post_form(
        &app,
        "/_remote_pulls/comment",
        Some(&format!("{session}; locale=es")),
        &format!("{form}&csrf={csrf}"),
    )
    .await;
    assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.body);
    assert_eq!(response.location(), "/_remote/instance-b/acme/demo?view=merge&number=7");
    let got = received(&mut rx);
    assert_eq!(got.method, "POST");
    assert_eq!(got.uri, "/_remote_pulls/comment");
    assert_signed(&got);
    assert_eq!(got.header("content-type"), Some("application/json"));
    assert_eq!(got.header("x-gitquarry-user-uid"), Some(uid.as_str()));
    assert_eq!(got.header("x-gitquarry-locale"), Some("es"));
    let json: serde_json::Value = serde_json::from_slice(&got.body).unwrap();
    assert_eq!(
        json,
        serde_json::json!({ "peer": "instance-b", "repo": "acme/demo", "number": 7, "body": "hi\nthere" })
    );
    assert_eq!(
        audited(&ctx).await,
        ["bob merge_request.comment _remote/instance-b/acme/demo!7 "]
    );
}

#[tokio::test]
async fn an_empty_remote_comment_is_not_sent_to_the_peer() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = answering(dir.path(), StatusCode::OK, COMMENTED).await;
    user(&ctx, "bob", false).await;
    let Session { cookie: session, csrf } = Session::login(&app, "bob").await;
    let form = format!("peer=instance-b&repo=acme%2Fdemo&number=7&body=+%0D%0A+&csrf={csrf}");

    let response = post_form(&app, "/_remote_pulls/comment", Some(&session), &form).await;

    assert_eq!(response.status, StatusCode::SEE_OTHER, "{}", response.body);
    assert_eq!(response.location(), "/_remote/instance-b/acme/demo?view=merge&number=7");
    assert_nothing_forwarded(&mut rx, "an empty comment");
    assert_eq!(audited(&ctx).await, [""; 0]);
}

/// The browser was left on the JSON federation answers core with (#1078).
#[tokio::test]
async fn a_remote_comment_that_was_not_taken_goes_back_with_the_reason() {
    for (status, answer, shown, trail) in [
        (
            StatusCode::BAD_GATEWAY,
            r#"{"error":"the peer refused the comment (403)"}"#,
            "refused the comment (403)",
            None,
        ),
        (
            StatusCode::BAD_GATEWAY,
            r#"{"error":"the peer said nothing","unconfirmed":true}"#,
            "the peer said nothing",
            Some("not confirmed by the peer"),
        ),
        (
            StatusCode::NOT_FOUND,
            "",
            "check the merge request for it before trying again",
            Some("no answer from federation"),
        ),
        (
            StatusCode::OK,
            "{}",
            "check the merge request for it before trying again",
            Some("no answer from federation"),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, app, _rx) = answering(dir.path(), status, answer).await;
        user(&ctx, "bob", false).await;
        let Session { cookie, csrf } = Session::login(&app, "bob").await;
        let form = format!("peer=instance-b&repo=acme%2Fdemo&number=7&body=hi&csrf={csrf}");

        let page = post_form(&app, "/_remote_pulls/comment", Some(&cookie), &form).await;

        assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
        assert_eq!(page.location(), "/_remote/instance-b/acme/demo?view=merge&number=7");
        let flash = page.cookie("gq_flash");
        assert!(flash.contains(&url_encode(shown)), "{flash}");
        let entry = |why| format!("bob merge_request.unconfirmed _remote/instance-b/acme/demo!7 action=comment, {why}");
        assert_eq!(audited(&ctx).await, Vec::from_iter(trail.map(entry)));
    }
}

#[tokio::test]
async fn a_remote_comment_over_the_limit_is_refused_before_reaching_federation() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = wired(dir.path()).await;
    user(&ctx, "bob", false).await;
    let Session { cookie, csrf } = Session::login(&app, "bob").await;
    let long = "x".repeat(64 * 1024 + 1);
    let form = format!("peer=instance-b&repo=acme%2Fdemo&number=7&body={long}&csrf={csrf}");

    let response = post_form(&app, "/_remote_pulls/comment", Some(&cookie), &form).await;

    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert_eq!(response.location(), "/_remote/instance-b/acme/demo?view=merge&number=7");
    assert_nothing_forwarded(&mut rx, "an oversize comment");
}

/// A core whose federation answers everything with `status` and `answer`.
async fn answering(
    root: &std::path::Path,
    status: StatusCode,
    answer: &'static str,
) -> (Arc<AppContext>, axum::Router, UnboundedReceiver<Received>) {
    let (tx, rx) = unbounded_channel();
    let federation = axum::Router::new()
        .fallback(
            move |state: State<UnboundedSender<Received>>, request: axum::extract::Request| async move {
                record(state, request).await;
                (status, answer)
            },
        )
        .with_state(tx);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, federation).await.unwrap() });
    let ctx = Arc::new(federated(root, url));
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    (ctx, app, rx)
}

/// Federation's answer to a comment the peer took.
const COMMENTED: &str = r#"{"ok":true}"#;

const NEW_MERGE: &str = "peer=instance-b&repo=acme%2Fdemo&source_repo=bob%2Fdemo&source_branch=+topic+\
                         &target_branch=main&title=A+title&description=Why%3F";

#[tokio::test]
async fn a_new_remote_merge_request_is_checked_forwarded_and_audited() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = answering(dir.path(), StatusCode::OK, r#"{"number":12}"#).await;
    user(&ctx, "bob", false).await;
    let post = async |cookie: Option<&str>, form: &str| post_form(&app, "/_remote_pulls/create", cookie, form).await;

    let page = post(None, NEW_MERGE).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert!(page.location().starts_with("/_login?"), "{}", page.location());
    let Session { cookie, csrf } = Session::login(&app, "bob").await;
    for form in [NEW_MERGE.to_string(), format!("{NEW_MERGE}&csrf=wrong")] {
        assert_eq!(post(Some(&cookie), &form).await.status, StatusCode::BAD_REQUEST);
    }
    assert_nothing_forwarded(&mut rx, "a forged merge request");
    assert_eq!(audited(&ctx).await, [] as [String; 0]);

    let page = post(
        Some(&format!("{cookie}; locale=es")),
        &format!("{NEW_MERGE}&csrf={csrf}"),
    )
    .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(page.location(), "/_remote/instance-b/acme/demo?view=merge&number=12");
    let got = received(&mut rx);
    assert_eq!(
        (got.method.as_str(), got.uri.as_str()),
        ("POST", "/_remote_pulls/create")
    );
    assert_signed(&got);
    assert_eq!(got.header("content-type"), Some("application/json"));
    assert_eq!(got.header("x-gitquarry-locale"), Some("es"));
    assert!(got.header("x-gitquarry-user-uid").is_some());
    let json: serde_json::Value = serde_json::from_slice(&got.body).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "peer": "instance-b", "repo": "acme/demo", "source_repo": "bob/demo", "source_branch": "topic",
            "target_branch": "main", "title": "A title", "description": "Why?",
        })
    );
    let trail = audited(&ctx).await;
    assert_eq!(trail.len(), 1, "{trail:?}");
    assert!(
        trail[0].starts_with("bob merge_request.create _remote/instance-b/acme/demo!12"),
        "{trail:?}"
    );
}

#[tokio::test]
async fn a_new_remote_merge_request_the_peer_would_refuse_for_its_form_is_not_sent() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = answering(dir.path(), StatusCode::OK, r#"{"number":12}"#).await;
    user(&ctx, "bob", false).await;
    let Session { cookie, csrf } = Session::login(&app, "bob").await;
    let long = "x".repeat(64 * 1024 + 1);
    let with = |key: &str, value: &str| {
        let fields = NEW_MERGE.split('&').map(|field| match field.split_once('=') {
            Some((name, _)) if name == key => format!("{name}={}", url_encode(value)),
            _ => field.to_string(),
        });
        fields.chain([format!("csrf={csrf}")]).collect::<Vec<_>>().join("&")
    };
    for (key, value) in [
        ("description", long.as_str()),
        ("description", "a\0b"),
        ("source_branch", ""),
        ("source_branch", "--upload-pack=x"),
        ("target_branch", "a..b"),
        ("source_repo", "../secret"),
        ("title", "a\nb"),
        ("repo", "../secret"),
    ] {
        let page = post_form(&app, "/_remote_pulls/create", Some(&cookie), &with(key, value)).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{key}={value:.40}");
        // What was typed isn't lost, unless there is no repo to show it for.
        assert_eq!(
            page.body.contains(r#"value="main""#),
            key != "repo" && key != "target_branch",
            "{key}"
        );
        assert_nothing_forwarded(&mut rx, key);
    }
    let blank = with("title", " ");
    let page = post_form(&app, "/_remote_pulls/create", Some(&cookie), &blank).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "the peer names it after its commit");
}

/// On an unlisted repo there is nothing to pick the target branch from, so it
/// is easily left empty (#1094).
#[tokio::test]
async fn a_new_remote_merge_request_says_which_branch_is_wrong() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = answering(dir.path(), StatusCode::OK, r#"{"number":12}"#).await;
    user(&ctx, "bob", false).await;
    let Session { cookie, csrf } = Session::login(&app, "bob").await;
    for (locale, source, target, message) in [
        ("en", "topic", " ", "the target branch is missing"),
        ("es", "topic", "", "falta la rama destino"),
        ("en", "", "main", "the source branch is missing"),
        ("es", "", "main", "falta la rama origen"),
        ("en", "topic", "a..b", "the target branch isn't a valid branch name"),
        ("es", "-x", "main", "la rama origen no es un nombre de rama válido"),
    ] {
        let form = format!(
            "peer=instance-b&repo=acme%2Fdemo&source_branch={}&target_branch={}&csrf={csrf}",
            url_encode(source),
            url_encode(target)
        );
        let cookie = format!("{cookie}; locale={locale}");
        let page = post_form(&app, "/_remote_pulls/create", Some(&cookie), &form).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{message}");
        assert!(page.body.contains(message), "{message}: {}", page.body);
        for field in ["source_branch", "target_branch"] {
            let input = page.body.split("<input").find(|input| input.contains(field)).unwrap();
            assert!(input.split('>').next().unwrap().contains(" required"), "{input}");
        }
    }
    assert_nothing_forwarded(&mut rx, "a form without a branch");
}

#[tokio::test]
async fn a_refused_remote_merge_request_keeps_what_was_typed() {
    for (status, answer, shown, trail) in [
        (
            StatusCode::BAD_GATEWAY,
            r#"{"error":"<b>because</b>"}"#,
            "&lt;b&gt;because&lt;/b&gt;",
            None,
        ),
        (
            StatusCode::BAD_GATEWAY,
            r#"{"error":"the peer said nothing","unconfirmed":true}"#,
            "the peer said nothing",
            Some("not confirmed by the peer"),
        ),
        (
            StatusCode::NOT_FOUND,
            "",
            "check the list for it before trying again",
            Some("no answer from federation"),
        ),
        (
            StatusCode::OK,
            "{}",
            "check the list for it before trying again",
            Some("no answer from federation"),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, app, _rx) = answering(dir.path(), status, answer).await;
        user(&ctx, "bob", false).await;
        let Session { cookie, csrf } = Session::login(&app, "bob").await;

        let form = format!("{NEW_MERGE}&csrf={csrf}");
        let page = post_form(&app, "/_remote_pulls/create", Some(&cookie), &form).await;

        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
        for text in [
            shown,
            "Why?",
            r#"value="bob/demo""#,
            r#"value="A title""#,
            r#"name="peer" value="instance-b""#,
        ] {
            assert!(page.body.contains(text), "{text}: {}", page.body);
        }
        let entry = |why| format!("bob merge_request.unconfirmed _remote/instance-b/acme/demo action=create, {why}");
        assert_eq!(audited(&ctx).await, Vec::from_iter(trail.map(entry)));
    }
}

/// Each comment costs the peer a request whatever repo or number it names, so
/// they count with the visits to its merge requests, and the refusal is the
/// same for all.
#[tokio::test]
async fn one_account_can_only_send_so_many_remote_comments() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, app, mut rx) = answering(dir.path(), StatusCode::OK, COMMENTED).await;
    user(&ctx, "alice", false).await;
    user(&ctx, "bob", false).await;
    let alice = Session::login(&app, "alice").await;
    let comment = async |session: &Session, form: &str| {
        let form = format!("{form}&csrf={}", session.csrf);
        post_form(&app, "/_remote_pulls/comment", Some(&session.cookie), &form).await
    };
    // Forged from another site, it must not use up what alice may send.
    for _ in 0..200 {
        let forged = "peer=instance-b&repo=acme%2Fdemo&number=1&body=hi&csrf=wrong";
        post_form(&app, "/_remote_pulls/comment", Some(&alice.cookie), forged).await;
    }

    let mut tried = 0;
    let refused = loop {
        let form = format!("peer=instance-b&repo=acme%2Fguess{tried}&number={tried}&body=hi");
        let page = comment(&alice, &form).await;
        if page.status != StatusCode::SEE_OTHER {
            break page;
        }
        received(&mut rx);
        tried += 1;
        assert!(tried <= 200, "{tried} comments in a row and no limit");
    };
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS, "{}", refused.body);
    assert_eq!(refused.headers[header::RETRY_AFTER], "60");
    assert!(tried >= 60, "only {tried} comments a minute");

    let long = "x".repeat(64 * 1024 + 1);
    for form in [
        "peer=instance-b&repo=acme%2Fdemo&number=7&body=hi".to_string(),
        "peer=nobody&repo=acme%2Fdemo&number=7&body=hi".to_string(),
        format!("peer=instance-b&repo=acme%2Fdemo&number=7&body={long}"),
    ] {
        let page = comment(&alice, &form).await;
        assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(page.body, refused.body);
    }
    for view in ["merges", "new_merge"] {
        let path = format!("/_remote/instance-b/acme/demo?view={view}");
        let page = get(&app, &path, Some(&alice.cookie)).await;
        assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS, "{view}");
    }
    let new = format!("{NEW_MERGE}&csrf={}", alice.csrf);
    let page = post_form(&app, "/_remote_pulls/create", Some(&alice.cookie), &new).await;
    assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(page.body, refused.body);
    assert_nothing_forwarded(&mut rx, "a request over the limit");

    let bob = Session::login(&app, "bob").await;
    let page = comment(&bob, "peer=instance-b&repo=acme%2Fdemo&number=7&body=hi").await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
}

fn url_encode(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

#[tokio::test]
async fn sister_routes_reach_federation_with_their_body_and_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, mut rx) = wired(dir.path()).await;
    for (method, path) in [
        ("POST", "/_federation/sister/handshake"),
        ("POST", "/_federation/sister/verify"),
        ("POST", "/_federation/sister/ban-event"),
        ("GET", "/_federation/sister/bans"),
        ("POST", "/_federation/sister/end"),
    ] {
        let body = if method == "POST" { r#"{"k":"v"}"# } else { "" };
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, "Bearer sister-secret")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        assert_eq!(send(&app, request).await.status, StatusCode::CREATED, "{method} {path}");
        let got = received(&mut rx);
        assert_signed(&got);
        assert_eq!((got.method.as_str(), got.uri.as_str()), (method, path));
        assert_eq!(got.header("authorization"), Some("Bearer sister-secret"));
        assert_eq!(got.body, Bytes::from(body));
    }
}

#[tokio::test]
async fn an_oversized_sister_body_is_refused_before_reaching_federation() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, mut rx) = wired(dir.path()).await;
    let request = Request::builder()
        .method("POST")
        .uri("/_federation/sister/ban-event")
        .body(Body::from(vec![b'x'; 3 * 1024 * 1024]))
        .unwrap();
    assert_eq!(send(&app, request).await.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_nothing_forwarded(&mut rx, "an oversized sister body");
}

#[tokio::test]
async fn an_oversized_public_api_body_is_refused_before_reaching_federation() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, app, mut rx) = wired(dir.path()).await;
    let request = Request::builder()
        .method("POST")
        .uri("/_api/pulls")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(vec![b'x'; 3 * 1024 * 1024]))
        .unwrap();
    assert_eq!(send(&app, request).await.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_nothing_forwarded(&mut rx, "an oversized body");
}

/// Federation answers with a page's content alone.
#[tokio::test]
async fn federation_s_pages_are_shown_inside_this_site_s_own() {
    let content = "<section>federation's own</section>";
    let html = move || std::future::ready(([(header::CACHE_CONTROL, "no-store")], axum::response::Html(content)));
    let federation = axum::Router::new()
        .route("/_peers", axum::routing::get(html))
        .route("/_account/tokens", axum::routing::get(html));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, federation).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(federated(dir.path(), url));
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    user(&ctx, "alice", true).await;
    let session = Session::login(&app, "alice").await;

    for path in ["/_peers", "/_account/tokens"] {
        let page = get(&app, path, Some(&session.cookie)).await;
        assert_eq!(page.status, StatusCode::OK, "{path}");
        assert_eq!(page.body.matches("<html").count(), 1, "{path}: {}", page.body);
        assert!(page.body.contains("rel=\"stylesheet\""), "{path}");
        assert!(page.body.contains("action=\"/_logout\""), "{path}: no top menu");
        assert!(page.body.contains(content), "{path}");
        assert!(!page.body.contains(" style="), "{path}");
        assert!(
            page.headers[header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .contains("no-store")
        );
        assert!(
            page.headers[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/html")
        );
    }
}

/// A federation that takes longer than the ordinary loopback timeout to
/// answer a fork, as one that copies a large repo does.
#[tokio::test]
async fn a_slow_fork_from_a_peer_is_waited_for_and_audited() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let federation = axum::Router::new().route(
        "/_internal-out/fork",
        axum::routing::post(|| async {
            tokio::time::sleep(gitquarry_wire::ipc::LOOPBACK_REQUEST_TIMEOUT + std::time::Duration::from_secs(1)).await;
            axum::Json(serde_json::json!({ "ok": true, "repo_uid": "new-uid" }))
        }),
    );
    tokio::spawn(async move { axum::serve(listener, federation).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(federated(dir.path(), url));
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    user(&ctx, "alice", true).await;
    let session = Session::login(&app, "alice").await;

    let fields = [
        ("peer", "acme"),
        ("source", "acme/demo"),
        ("namespace", "alice"),
        ("name", "demo"),
    ];
    let page = session.post(&app, "/_fork/acme/demo", &fields).await;

    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(page.location(), "/alice/demo");
    let audit = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    assert!(audit.iter().any(|e| e.detail.as_deref() == Some("acme:acme/demo")));
}

/// A core whose federation answers everything with these `x-gitquarry-audit`
/// headers.
async fn reporting(root: &std::path::Path, reports: &'static [&'static str]) -> (Arc<AppContext>, axum::Router) {
    let federation = axum::Router::new().fallback(move || async move {
        let headers = reports.iter().map(|report| (gitquarry_wire::AUDIT_HEADER, *report));
        let mut response = "a page".into_response();
        for (name, value) in headers {
            response.headers_mut().append(name, value.parse().unwrap());
        }
        response
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, federation).await.unwrap() });
    let ctx = Arc::new(federated(root, url));
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    (ctx, app)
}

/// `actor action target detail` of every entry, oldest first.
async fn audited(ctx: &AppContext) -> Vec<String> {
    let mut entries = gitquarry_core::storage::audit::list_recent(&ctx.backend(), &ctx.cipher)
        .await
        .unwrap();
    entries.reverse();
    entries
        .into_iter()
        .map(|e| {
            let detail = e.detail.unwrap_or_default();
            format!("{} {} {} {detail}", e.actor, e.action, e.target)
        })
        .collect()
}

/// Nobody is logged in when a sister ends the relationship; federation checked
/// its secret and names it.
#[tokio::test]
async fn an_ending_by_a_sister_is_audited_under_its_name() {
    const END: &str = "action=peer.end_sister&target=sis";
    let call = |path: &str| Request::post(path).body(Body::empty()).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = reporting(dir.path(), &[END]).await;
    for path in ["/_federation/sister/ban-event", "/_api/sister/end"] {
        send(&app, call(path)).await;
    }
    assert_eq!(audited(&ctx).await, [""; 0]);
    let page = send(&app, call("/_federation/sister/end")).await;
    assert!(!page.headers.contains_key(gitquarry_wire::AUDIT_HEADER));
    assert_eq!(audited(&ctx).await, ["sister:sis peer.end_sister sis "]);

    let dir = tempfile::tempdir().unwrap();
    let (ctx, app) = reporting(dir.path(), &["action=peer.ban&target=sis"]).await;
    send(&app, call("/_federation/sister/end")).await;
    assert_eq!(audited(&ctx).await, [""; 0]);
}

/// Only federation knows whether an action on its pages worked, and only core
/// who asked for it and where the trail is.
#[tokio::test]
async fn what_federation_did_is_audited_under_the_session_s_user() {
    for (path, report, entry) in [
        (
            "/_peers",
            "action=peer.ban&target=Jos%C3%A9&detail=sends+spam&actor=mallory",
            "alice peer.ban Jos\u{e9} sends spam",
        ),
        (
            "/_account/tokens",
            "action=federation_token.revoke&target=uid-1&detail=owner%3Dalice",
            "alice federation_token.revoke uid-1 owner=alice",
        ),
        (
            "/_account/tokens",
            "action=peer_credential.link&target=acme",
            "alice peer_credential.link acme ",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, app) = reporting(dir.path(), Vec::leak(vec![report])).await;
        user(&ctx, "alice", true).await;
        let alice = Session::login(&app, "alice").await;

        // A page that is only read changes nothing, whatever it says.
        let response = get(&app, path, Some(&alice.cookie)).await;
        assert!(response.headers.get(gitquarry_wire::AUDIT_HEADER).is_none());
        assert!(audited(&ctx).await.is_empty(), "GET {path}");

        let body = format!("action=ban_peer&csrf={}", alice.csrf);
        let response = post_form(&app, path, Some(&alice.cookie), &body).await;
        assert_eq!(response.status, StatusCode::OK);
        assert!(response.headers.get(gitquarry_wire::AUDIT_HEADER).is_none());
        assert_eq!(audited(&ctx).await, [entry]);
    }
}

/// Linking a sister calls the other instance, which may take its time.
#[tokio::test]
async fn an_action_slower_than_the_loopback_timeout_is_waited_for_and_audited() {
    let federation = axum::Router::new().fallback(|| async {
        tokio::time::sleep(gitquarry_wire::ipc::LOOPBACK_REQUEST_TIMEOUT + std::time::Duration::from_secs(1)).await;
        let report = "action=peer.request_sister&target=acme";
        ([(gitquarry_wire::AUDIT_HEADER, report)], "a page")
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, federation).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(federated(dir.path(), url));
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    user(&ctx, "alice", true).await;
    let alice = Session::login(&app, "alice").await;

    let body = format!("action=request_sister&name=acme&reauth={PASSWORD}&csrf={}", alice.csrf);
    let response = post_form(&app, "/_peers", Some(&alice.cookie), &body).await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert_eq!(audited(&ctx).await, ["alice peer.request_sister acme "]);
}

/// Federation may have made the change before it went away, so the trail says
/// who asked for what. Nothing typed as a secret is in it.
#[tokio::test]
async fn an_action_that_got_no_answer_is_audited_as_unconfirmed() {
    use tokio::io::AsyncReadExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = stream.read(&mut [0; 64 * 1024]).await;
        }
    });
    for (path, form, entry) in [
        (
            "/_peers",
            "action=ban_peer&name=acme",
            "alice peer.unconfirmed acme action=ban_peer, no answer from federation",
        ),
        (
            "/_account/tokens",
            "action=revoke&uid=uid-1",
            "alice federation_token.unconfirmed uid-1 action=revoke, no answer from federation",
        ),
        (
            "/_account/tokens",
            "action=link_peer&peer=acme&secret=s3cr3t",
            "alice peer_credential.unconfirmed acme action=link_peer, no answer from federation",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(federated(dir.path(), url.clone()));
        let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
        user(&ctx, "alice", true).await;
        let alice = Session::login(&app, "alice").await;

        let page = get(&app, path, Some(&alice.cookie)).await;
        assert_eq!(page.status, StatusCode::BAD_GATEWAY, "{path}");
        assert!(audited(&ctx).await.is_empty(), "GET {path}");

        let body = format!("{form}&csrf={}", alice.csrf);
        let response = post_form(&app, path, Some(&alice.cookie), &body).await;
        assert_eq!(response.status, StatusCode::BAD_GATEWAY, "{form}");
        assert_eq!(audited(&ctx).await, [entry]);
    }
}

/// The same for a write on a peer, whose form nothing has checked.
#[tokio::test]
async fn a_write_on_a_peer_that_got_no_answer_is_audited_as_unconfirmed() {
    use tokio::io::AsyncReadExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hangs_up = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = stream.read(&mut [0; 64 * 1024]).await;
        }
    });
    let long = "p".repeat(300);
    let comment = format!("peer=%0Aac%00me{long}&repo=acme%2Fdemo&number=7&body=hi");
    let entries = [
        (
            "/_remote_pulls/comment",
            comment.as_str(),
            format!("_remote/acme{}/acme/demo!7 action=comment", &long[..196]),
        ),
        (
            "/_remote_pulls/create",
            NEW_MERGE,
            "_remote/instance-b/acme/demo action=create".to_string(),
        ),
    ];
    for (url, reached) in [(hangs_up.as_str(), true), ("http://127.0.0.1:1", false)] {
        for (path, form, entry) in &entries {
            let dir = tempfile::tempdir().unwrap();
            let ctx = Arc::new(federated(dir.path(), url.to_string()));
            let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
            user(&ctx, "alice", false).await;
            let alice = Session::login(&app, "alice").await;

            post_form(&app, path, Some(&alice.cookie), &format!("{form}&csrf={}", alice.csrf)).await;

            let entry = format!("alice merge_request.unconfirmed {entry}, no answer from federation");
            assert_eq!(audited(&ctx).await, Vec::from_iter(reached.then_some(entry)), "{path}");
        }
    }
}

/// One that never reached federation changed nothing.
#[tokio::test]
async fn an_action_with_no_federation_to_take_it_is_not_audited() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(federated(dir.path(), url));
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    user(&ctx, "alice", true).await;
    let alice = Session::login(&app, "alice").await;

    let body = format!("action=ban_peer&name=acme&csrf={}", alice.csrf);
    let response = post_form(&app, "/_peers", Some(&alice.cookie), &body).await;

    assert_eq!(response.status, StatusCode::BAD_GATEWAY);
    assert!(audited(&ctx).await.is_empty());
}

/// The trail says nothing federation has no say in, nor what a client or a
/// caller of its public API put there.
#[tokio::test]
async fn no_other_report_reaches_the_audit_trail_or_the_client() {
    for (path, reports) in [
        ("/_peers", &["action=user.toggle_admin&target=mallory"][..]),
        ("/_peers", &["action=federation_token.revoke&target=uid-1"]),
        ("/_account/tokens", &["action=peer.ban&target=acme"]),
        ("/_peers", &["action=peer.ban&target=a", "action=peer.ban&target=b"]),
        ("/_peers", &["not a report"]),
        // A module of an earlier version.
        ("/_peers", &[]),
        ("/_api/pulls", &["action=peer.ban&target=acme"]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, app) = reporting(dir.path(), reports).await;
        user(&ctx, "alice", true).await;
        let alice = Session::login(&app, "alice").await;
        let request = Request::post(path)
            .header(header::COOKIE, &alice.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(gitquarry_wire::AUDIT_HEADER, "action=peer.ban&target=forged")
            .body(Body::from(format!("action=ban_peer&csrf={}", alice.csrf)))
            .unwrap();
        let response = send(&app, request).await;
        assert_eq!(response.status, StatusCode::OK, "{path} {reports:?}");
        assert!(response.body.contains("a page"));
        assert!(
            response.headers.get(gitquarry_wire::AUDIT_HEADER).is_none(),
            "{path} {reports:?}"
        );
        assert!(audited(&ctx).await.is_empty(), "{path} {reports:?}");
    }
}

/// Only a request federation never took leaves the code good. An answer that
/// tells of no change may be of one whose write was stored and reported lost.
#[tokio::test]
async fn a_code_counts_again_only_when_federation_took_no_request() {
    use tokio::io::AsyncReadExt;

    let hangs_up = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent = format!("http://{}", hangs_up.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = hangs_up.accept().await {
            let _ = stream.read(&mut [0; 64 * 1024]).await;
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let unreachable = Arc::new(federated(&at("unreachable"), "http://127.0.0.1:1".to_string()));
    let unanswered = Arc::new(federated(&at("unanswered"), silent));
    let other_release = gitquarry_test_support::module_process::peer_at_another_wire_version().await;
    let other_release = Arc::new(federated(&at("other release"), other_release));
    let router = |ctx: &Arc<AppContext>| gitquarry_webui::webui::router(Arc::clone(ctx));
    for (ctx, app, spent) in [
        (Arc::clone(&unreachable), router(&unreachable), false),
        (Arc::clone(&unanswered), router(&unanswered), true),
        (Arc::clone(&other_release), router(&other_release), false),
    ]
    .into_iter()
    .chain([
        with_spent(reporting(&at("nothing told"), &[]).await, true),
        with_spent(reporting(&at("done"), &["action=peer.add&target=acme"]).await, true),
    ]) {
        user(&ctx, "alice", true).await;
        let alice = Session::login(&app, "alice").await;
        let (stored, etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
            .await
            .unwrap();
        let mut stored = stored.unwrap();
        let secret = gitquarry_auth_crypto::totp::generate_secret();
        stored.totp_secret = Some(secret.clone());
        stored.totp_enabled = true;
        let _ = access::put_user(ctx.backend().as_ref(), &ctx.cipher, &stored, etag.as_deref())
            .await
            .unwrap();
        let code = gitquarry_test_support::authenticator::live_code(&secret);
        let step = gitquarry_auth_crypto::totp::matching_step(&secret, &code).unwrap();

        let add = [("action", "add_peer"), ("name", "acme"), ("reauth", code.as_str())];
        alice.post(&app, "/_peers", &add).await;

        let (stored, _etag) = access::get_user(ctx.latest_backend().as_ref(), &ctx.cipher, "alice")
            .await
            .unwrap();
        assert_eq!(
            stored.unwrap().totp_last_step >= step,
            spent,
            "{:?}",
            audited(&ctx).await
        );
    }
}

fn with_spent((ctx, app): (Arc<AppContext>, axum::Router), spent: bool) -> (Arc<AppContext>, axum::Router, bool) {
    (ctx, app, spent)
}

/// Federation hands it back to core, which forks for that account alone (#1605).
#[tokio::test]
async fn a_fork_from_a_peer_names_the_account_that_asked_for_it() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (asked, mut forks) = unbounded_channel();
    let federation = axum::Router::new().route(
        "/_internal-out/fork",
        axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| async move {
            asked.send(body).unwrap();
            axum::Json(serde_json::json!({ "ok": true, "repo_uid": "new-uid" }))
        }),
    );
    tokio::spawn(async move { axum::serve(listener, federation).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(federated(dir.path(), url));
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    user(&ctx, "alice", false).await;
    let (alice, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    let session = Session::login(&app, "alice").await;

    let fields = [
        ("peer", "acme"),
        ("source", "acme/demo"),
        ("namespace", "alice"),
        ("name", "demo"),
    ];
    let page = session.post(&app, "/_fork/acme/demo", &fields).await;

    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    let fork = forks.recv().await.unwrap();
    assert_eq!(fork["acting_username"], "alice");
    assert_eq!(fork["acting_uid"], alice.unwrap().uid.as_str());
}
