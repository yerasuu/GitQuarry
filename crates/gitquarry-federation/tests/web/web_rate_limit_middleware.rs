//! The public-route rate limit as a caller meets it: requests through
//! `web::router`, keyed on the `X-Forwarded-For` core's proxy sets.

use axum::body::Body;
use axum::extract::Query;
use axum::http::{Request, StatusCode, header};
use axum::{Json, routing};
use gitquarry_federation::access;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn test_state(root: &std::path::Path, peer_override_by_ip: bool) -> Arc<FederationState> {
    Arc::new(FederationState {
        rate_limit_public_max: 1,
        rate_limit_peer_override_by_ip: peer_override_by_ip,
        ..Arc::unwrap_or_clone(federation_state(root, "http://127.0.0.1:1"))
    })
}

/// `true` unless the rate limit turned the request away.
async fn allowed(state: &Arc<FederationState>, ip: &str, bearer: Option<&str>) -> bool {
    let mut req = Request::get("/_api/instance").header("x-forwarded-for", ip);
    if let Some(bearer) = bearer {
        req = req.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    }
    send(&router(Arc::clone(state)), req.body(Body::empty()).unwrap())
        .await
        .status
        != StatusCode::TOO_MANY_REQUESTS
}

async fn seed_boosted_peer(state: &Arc<FederationState>) {
    let peer = Peer {
        name: "acme".to_string(),
        // Matched on host alone: scheme, port and path are stripped.
        web_base_url: "https://1.2.3.4:8443/gitquarry".to_string(),
        git_base_url: "ssh://1.2.3.4:2222".to_string(),
        rate_limit_override: Some(100),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn peer_override_applies_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), true);
    seed_boosted_peer(&state).await;
    // Instance ceiling is 1, but the matching peer's override is 100 —
    // both calls succeed only if the override actually applied.
    assert!(allowed(&state, "1.2.3.4", None).await);
    assert!(allowed(&state, "1.2.3.4", None).await);
}

#[tokio::test]
async fn peer_override_disabled_falls_back_to_the_instance_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), false);
    seed_boosted_peer(&state).await;
    // Same boosted peer, same IP, but the toggle is off: capped at the
    // instance-wide ceiling (1) regardless.
    assert!(allowed(&state, "1.2.3.4", None).await);
    assert!(!allowed(&state, "1.2.3.4", None).await);
}

async fn seed_peer_at(state: &Arc<FederationState>, web_base_url: &str, git_base_url: &str) {
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: web_base_url.to_string(),
        git_base_url: git_base_url.to_string(),
        rate_limit_override: Some(100),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

/// A peer linked by name calls from what that name resolves to (FED-P-003).
#[tokio::test]
async fn a_peer_linked_by_dns_name_gets_its_override_at_the_address_it_resolves_to() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), true);
    seed_peer_at(&state, "https://localhost:8443", "ssh://localhost:2222").await;
    assert!(allowed(&state, "127.0.0.1", None).await);
    assert!(allowed(&state, "127.0.0.1", None).await);
    // An address the name doesn't resolve to stays at the instance ceiling.
    assert!(allowed(&state, "203.0.113.9", None).await);
    assert!(!allowed(&state, "203.0.113.9", None).await);
}

/// A ban cuts a peer off everywhere, its raised ceiling included.
#[tokio::test]
async fn a_banned_peer_loses_its_override() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), true);
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: "https://1.2.3.4".to_string(),
        git_base_url: "ssh://1.2.3.4".to_string(),
        rate_limit_override: Some(100),
        banned: true,
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
    assert!(allowed(&state, "1.2.3.4", None).await);
    assert!(!allowed(&state, "1.2.3.4", None).await);
}

/// Behind a reverse proxy core may key every caller by the proxy's own
/// internal address: a peer's name pointed there must not boost them all.
#[tokio::test]
async fn a_peer_name_resolving_to_an_internal_address_carries_no_override_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FederationState {
        peer_transport: gitquarry_federation::validate::PeerTransport::SecureOnly,
        ..Arc::unwrap_or_clone(test_state(dir.path(), true))
    });
    seed_peer_at(&state, "https://localhost:8443", "ssh://localhost:2222").await;
    assert!(allowed(&state, "127.0.0.1", None).await);
    assert!(!allowed(&state, "127.0.0.1", None).await);
}

/// Core sends an IPv6 caller as its /64, never the address itself.
#[tokio::test]
async fn an_ipv6_peer_gets_its_override_for_its_whole_64() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), true);
    seed_peer_at(&state, "https://[2001:db8:1:2::5]:8443", "ssh://[2001:db8:1:2::5]:2222").await;
    assert!(allowed(&state, "2001:db8:1:2::/64", None).await);
    assert!(allowed(&state, "2001:db8:1:2::/64", None).await);
    assert!(allowed(&state, "2001:db8:1:3::/64", None).await);
    assert!(!allowed(&state, "2001:db8:1:3::/64", None).await);
}

/// A name that doesn't resolve leaves the instance ceiling in place, quickly.
#[tokio::test]
async fn a_peer_name_that_does_not_resolve_costs_no_override_and_no_hang() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), true);
    seed_peer_at(&state, "https://nowhere.invalid", "ssh://nowhere.invalid").await;
    let began = std::time::Instant::now();
    assert!(allowed(&state, "127.0.0.1", None).await);
    assert!(!allowed(&state, "127.0.0.1", None).await);
    assert!(
        began.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
}

#[tokio::test]
async fn a_bearer_that_resolves_to_no_token_is_still_held_to_the_public_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), false);
    assert!(allowed(&state, "5.6.7.8", Some("token_garbage")).await);
    assert!(!allowed(&state, "5.6.7.8", Some("token_garbage")).await);
    // The ceiling is per caller, not global.
    assert!(allowed(&state, "9.9.9.9", None).await);
}

async fn status_of(state: &Arc<FederationState>, req: axum::http::request::Builder) -> StatusCode {
    let req = req.header("x-forwarded-for", "5.6.7.8").body(Body::from("{}")).unwrap();
    send(&router(Arc::clone(state)), req).await.status
}

/// How many requests like `req` pass before the first 429, of 20.
async fn passed(state: &Arc<FederationState>, req: impl Fn() -> axum::http::request::Builder) -> usize {
    for n in 0..20 {
        if status_of(state, req()).await == StatusCode::TOO_MANY_REQUESTS {
            return n;
        }
    }
    20
}

/// A merge request call makes core do several times the work of a plain one,
/// so it takes as much more of the caller's allowance.
#[tokio::test]
async fn a_merge_request_call_counts_for_the_core_calls_it_makes() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    // The same bucket each time, with nothing spent yet.
    let with = |public, token| {
        Arc::new(FederationState {
            rate_limit_public_max: public,
            rate_limit_token_max: token,
            rate_limiter: Default::default(),
            ..state.as_ref().clone()
        })
    };
    let (_, secret) = gitquarry_federation::domain::token::create(
        state.backend.as_ref(),
        &state.cipher,
        &gitquarry_test_support::token_owner("alice"),
        "pulls",
        [gitquarry_wire::Uid::from("uid".to_string())].into_iter().collect(),
        true,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let bearer = format!("Bearer {secret}");

    assert_eq!(passed(&with(12, 12), || Request::get("/_api/instance")).await, 12);
    assert_eq!(passed(&with(12, 12), || Request::get("/_api/pulls?repo=a/b")).await, 6);
    for (method, path, allowed) in [
        ("GET", "/_api/instance", 12),
        ("GET", "/_api/pulls?repo=a/b", 3),
        ("GET", "/_api/pulls/detail?repo=a/b&number=1", 3),
        ("POST", "/_api/pulls", 2),
        ("POST", "/_api/pulls/comment", 4),
        ("POST", "/_api/pulls/merge", 4),
    ] {
        let state = with(12, 12);
        let req = || {
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::AUTHORIZATION, &bearer)
        };
        assert_eq!(passed(&state, req).await, allowed, "{method} {path}");
    }
    // A ceiling under the cost of one call still lets one through per window.
    assert_eq!(passed(&with(1, 1), || Request::get("/_api/pulls?repo=a/b")).await, 1);
}

/// Core as the repo routes see it, counting the calls it gets: `acme/open` is
/// public and each `acme/<uid>` is readable by whoever asks.
async fn spawn_counting_core() -> (String, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let app = axum::Router::new()
        .route(
            "/_internal/repos/public",
            routing::get(|| async { Json(json!([{ "name": "acme/open", "description": null }])) }),
        )
        .route(
            "/_internal/repos/visible",
            routing::post(|Json(req): Json<serde_json::Value>| async move {
                let of_token = req["uids"].as_array().unwrap().iter();
                let mut names = vec!["acme/open".to_string()];
                names.extend(of_token.map(|uid| format!("acme/{}", uid.as_str().unwrap())));
                let repos = names.iter().map(|name| json!({ "name": name, "description": null }));
                Json(repos.collect::<Vec<_>>())
            }),
        )
        .route(
            "/_internal/repos/uid-for-name",
            routing::get(|Query(query): Query<HashMap<String, String>>| async move {
                Json(json!({ "uid": query["name"].trim_start_matches("acme/") }))
            }),
        )
        .route(
            "/_internal/repos/authorize-and-summarize",
            routing::post(|Json(req): Json<serde_json::Value>| async move {
                let name = format!("acme/{}", req["uid"].as_str().unwrap());
                Json(json!({ "ok": true, "repo": { "name": name, "description": null } }))
            }),
        )
        .layer(axum::middleware::map_request(move |req: Request<Body>| {
            counted.fetch_add(1, Ordering::Relaxed);
            async move { req }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/_internal", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, calls)
}

/// More repos than the default allowance of a token: at a call for each, one
/// listing would leave its owner without requests for the rest of the window.
#[tokio::test]
async fn a_token_s_repo_listing_is_one_call_to_core_however_many_repos_it_names() {
    let dir = tempfile::tempdir().unwrap();
    let (core, calls) = spawn_counting_core().await;
    let base = federation_state(dir.path(), &core);
    let (_, secret) = gitquarry_federation::domain::token::create(
        base.backend.as_ref(),
        &base.cipher,
        &gitquarry_test_support::token_owner("alice"),
        "listing",
        (0..150).map(|n| gitquarry_wire::Uid::from(format!("r{n}"))).collect(),
        false,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let bearer = format!("Bearer {secret}");
    for (path, allowed) in [
        ("/_api/repos", 12),
        ("/_api/repos/acme/r4", 4),
        ("/_api/repos/acme/open", 4),
        ("/_api/repos/acme/elsewhere", 4),
    ] {
        let state = Arc::new(FederationState {
            rate_limit_token_max: 12,
            rate_limiter: Default::default(),
            ..base.as_ref().clone()
        });
        let before = calls.load(Ordering::Relaxed);
        let req = || Request::get(path).header(header::AUTHORIZATION, &bearer);
        assert_eq!(passed(&state, req).await, allowed, "{path}");
        let made = calls.load(Ordering::Relaxed) - before;
        assert!(made <= 12, "{path}: {made} calls to core for an allowance of 12");
    }
    let one = async |path: &str| {
        let req = Request::get(path).header(header::AUTHORIZATION, &bearer);
        send(&router(Arc::clone(&base)), req.body(Body::empty()).unwrap()).await
    };
    let listed: Vec<serde_json::Value> = serde_json::from_str(&one("/_api/repos").await.body).unwrap();
    assert_eq!(listed.len(), 151);
    let page = one("/_api/repos/acme/r4").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("acme/r4"), "{}", page.body);
    assert_eq!(one("/_api/repos/acme/open").await.status, StatusCode::OK);
    assert_eq!(one("/_api/repos/acme/elsewhere").await.status, StatusCode::NOT_FOUND);
}

/// A client past its share of unknown tokens has none looked up, although its
/// own ceiling (a peer's override here) still has room. Only access tokens: a
/// sister's secret is a credential of another kind.
#[tokio::test]
async fn an_ignored_token_opens_nothing_and_a_sister_secret_still_does() {
    let dir = tempfile::tempdir().unwrap();
    let state = test_state(dir.path(), true);
    seed_boosted_peer(&state).await;
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    gitquarry_federation::sister::request(backend, cipher, "acme")
        .await
        .unwrap();
    gitquarry_federation::sister::confirm_after_handshake(backend, cipher, "acme", "sister-secret")
        .await
        .unwrap();
    let (_, secret) = gitquarry_federation::domain::token::create(
        backend,
        cipher,
        &gitquarry_test_support::token_owner("alice"),
        "pulls",
        [gitquarry_wire::Uid::from("uid".to_string())].into_iter().collect(),
        gitquarry_federation::domain::token::Ceiling {
            write: true,
            merge: true,
        },
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let merge = async |ip: &str| {
        let req = Request::post("/_api/pulls/merge")
            .header("x-forwarded-for", ip)
            .header(header::AUTHORIZATION, format!("Bearer {secret}"))
            .body(Body::from(r#"{"repo":"alice/demo","number":1}"#))
            .unwrap();
        send(&router(Arc::clone(&state)), req).await.status
    };

    let bans = async || {
        let req = Request::get("/_federation/sister/bans")
            .header("x-forwarded-for", "1.2.3.4")
            .header(header::AUTHORIZATION, "Bearer sister-secret")
            .body(Body::empty())
            .unwrap();
        send(&router(Arc::clone(&state)), req).await.status
    };

    // Nor is it an unknown token, which would spend the share of its instance.
    assert_eq!(bans().await, StatusCode::OK);

    assert!(allowed(&state, "1.2.3.4", Some("token_garbage")).await);
    assert_eq!(merge("1.2.3.4").await, StatusCode::TOO_MANY_REQUESTS);
    // From elsewhere the same token resolves, and core is asked (and is down).
    assert_eq!(merge("9.9.9.9").await, StatusCode::BAD_GATEWAY);

    assert_eq!(bans().await, StatusCode::OK);
}

/// Whoever shares an address with a client that sent unknown tokens, and whose
/// own token this server hasn't seen lately, is told to come back later: a 401 would say that its token was revoked, and a list
/// without its repos that they are gone.
#[tokio::test]
async fn a_real_token_behind_a_spent_address_is_never_answered_as_a_wrong_one() {
    let dir = tempfile::tempdir().unwrap();
    let (core, calls) = spawn_counting_core().await;
    // Room left in the public bucket, so that only the unknown tokens count.
    let state = Arc::new(FederationState {
        rate_limit_public_max: 100,
        ..Arc::unwrap_or_clone(federation_state(dir.path(), &core))
    });
    let (_, secret) = gitquarry_federation::domain::token::create(
        state.backend.as_ref(),
        &state.cipher,
        &gitquarry_test_support::token_owner("alice"),
        "listing",
        [gitquarry_wire::Uid::from("mine".to_string())].into_iter().collect(),
        true,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let get = async |path: &str, ip: &str, bearer: Option<&str>| {
        let mut req = Request::get(path).header("x-forwarded-for", ip);
        if let Some(bearer) = bearer {
            req = req.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
        }
        send(&router(Arc::clone(&state)), req.body(Body::empty()).unwrap()).await
    };
    for _ in 0..100 {
        state
            .rate_limiter
            .record_unresolved_token("5.6.7.8", 100, state.rate_limit_public_window);
    }
    let before = calls.load(Ordering::Relaxed);
    for path in [
        "/_api/repos",
        "/_api/repos/acme/mine",
        "/_api/pulls?repo=acme/mine",
        "/_api/pulls/detail?repo=acme/mine&number=1",
    ] {
        let page = get(path, "5.6.7.8", Some(&secret)).await;
        assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS, "{path}: {}", page.body);
    }
    assert_eq!(calls.load(Ordering::Relaxed), before, "core was asked");

    // What needs no token is still answered, and so is the token elsewhere.
    let page = get("/_api/repos", "5.6.7.8", None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = get("/_api/instance", "5.6.7.8", Some(&secret)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = get("/_api/repos", "9.9.9.9", Some(&secret)).await;
    assert!(page.body.contains("acme/mine"), "{}", page.body);
}

/// While the bucket can't be read nobody knows which tokens are real, so none
/// counts as unknown against the address it came from.
#[tokio::test]
async fn a_token_that_could_not_be_looked_up_does_not_count_as_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = spawn_counting_core().await;
    let state = Arc::new(FederationState {
        rate_limit_public_max: 1,
        ..Arc::unwrap_or_clone(federation_state(dir.path(), &core))
    });
    let (_, secret) = gitquarry_federation::domain::token::create(
        state.backend.as_ref(),
        &state.cipher,
        &gitquarry_test_support::token_owner("alice"),
        "listing",
        [gitquarry_wire::Uid::from("mine".to_string())].into_iter().collect(),
        false,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    // Shares the rate limiter, and fails to open whatever it reads.
    let unreadable = Arc::new(FederationState {
        cipher: Arc::new(s3db::Cipher::derive("another passphrase", &Default::default()).unwrap()),
        ..state.as_ref().clone()
    });
    let list = async |state: &Arc<FederationState>| {
        let req = Request::get("/_api/repos")
            .header("x-forwarded-for", "5.6.7.8")
            .header(header::AUTHORIZATION, format!("Bearer {secret}"))
            .body(Body::empty())
            .unwrap();
        send(&router(Arc::clone(state)), req).await
    };
    assert_eq!(list(&unreadable).await.status, StatusCode::BAD_GATEWAY);

    let page = list(&state).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("acme/mine"), "{}", page.body);
}

/// An address that has spent its share of unknown tokens, shared by everybody
/// in the test.
struct SpentAddress {
    state: Arc<FederationState>,
    _dir: tempfile::TempDir,
}

const ADDRESS: &str = "5.6.7.8";

impl SpentAddress {
    /// Its allowance is spent by [`Self::spend`], not yet.
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (core, _) = spawn_counting_core().await;
        let state = Arc::new(FederationState {
            rate_limit_public_max: 100,
            rate_limit_token_max: 10_000,
            ..Arc::unwrap_or_clone(federation_state(dir.path(), &core))
        });
        Self { state, _dir: dir }
    }

    fn spend(&self) {
        for _ in 0..100 {
            self.state
                .rate_limiter
                .record_unresolved_token(ADDRESS, 100, self.state.rate_limit_public_window);
        }
    }

    /// A token of alice's for `acme/mine`: its uid and its secret.
    async fn token(&self) -> (String, String) {
        let (token, secret) = gitquarry_federation::domain::token::create(
            self.state.backend.as_ref(),
            &self.state.cipher,
            &gitquarry_test_support::token_owner("alice"),
            "listing",
            [gitquarry_wire::Uid::from("mine".to_string())].into_iter().collect(),
            false,
            None,
        )
        .await
        .unwrap()
        .unwrap();
        (token.uid.to_string(), secret)
    }

    async fn get(&self, path: &str, secret: &str) -> gitquarry_test_support::Page {
        let req = Request::get(path)
            .header("x-forwarded-for", ADDRESS)
            .header(header::AUTHORIZATION, format!("Bearer {secret}"))
            .body(Body::empty())
            .unwrap();
        send(&router(Arc::clone(&self.state)), req).await
    }

    async fn list(&self, secret: &str) -> StatusCode {
        self.get("/_api/repos", secret).await.status
    }
}

/// Several instances behind one proxy share its address, and one of them
/// sending unknown tokens used to lock the others out.
#[tokio::test]
async fn a_token_that_resolved_lately_still_works_behind_a_spent_address() {
    let address = SpentAddress::new().await;
    let (_, known) = address.token().await;
    let (_, unseen) = address.token().await;
    assert_eq!(address.list(&known).await, StatusCode::OK);
    address.spend();

    for path in ["/_api/repos", "/_api/repos/acme/mine"] {
        let page = address.get(path, &known).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        assert!(page.body.contains("acme/mine"), "{path}: {}", page.body);
    }
    assert_eq!(address.list(&unseen).await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(address.list("token_garbage").await, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_revoked_token_is_not_kept_alive_by_having_resolved_lately() {
    let address = SpentAddress::new().await;
    let (uid, secret) = address.token().await;
    assert_eq!(address.list(&secret).await, StatusCode::OK);
    address.spend();
    let (backend, cipher) = (address.state.backend.as_ref(), &address.state.cipher);
    assert!(
        gitquarry_federation::domain::token::revoke(
            backend,
            cipher,
            &gitquarry_test_support::token_owner("alice"),
            &uid
        )
        .await
        .unwrap()
    );

    let page = address.get("/_api/repos", &secret).await;
    assert!(!page.body.contains("acme/mine"), "{}", page.body);
    // Looked up once, then an unknown token like any other.
    assert_eq!(address.list(&secret).await, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_token_unused_for_a_while_is_no_longer_let_through() {
    let address = SpentAddress::new().await;
    let (_, secret) = address.token().await;
    assert_eq!(address.list(&secret).await, StatusCode::OK);
    address.spend();
    let wait = async |minutes: u64| {
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(minutes * 60)).await;
        tokio::time::resume();
    };

    // Each use counts as the last one.
    for _ in 0..3 {
        wait(9).await;
        assert_eq!(address.list(&secret).await, StatusCode::OK);
    }
    wait(11).await;
    assert_eq!(address.list(&secret).await, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn only_so_many_tokens_are_remembered_and_the_oldest_goes_first() {
    let address = SpentAddress::new().await;
    let (_, first) = address.token().await;
    let (_, second) = address.token().await;
    for secret in [&first, &second] {
        assert_eq!(address.list(secret).await, StatusCode::OK);
    }
    for _ in 0..1023 {
        let (_, secret) = address.token().await;
        assert_eq!(address.get("/_api/instance", &secret).await.status, StatusCode::OK);
    }
    address.spend();

    assert_eq!(address.list(&first).await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(address.list(&second).await, StatusCode::OK);
}
