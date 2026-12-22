//! The public-route rate limit as a caller meets it: requests through
//! `web::router`, keyed on the `X-Forwarded-For` core's proxy sets.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_federation::access;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use std::sync::Arc;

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
    access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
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
    access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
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
    access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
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
        "alice",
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
