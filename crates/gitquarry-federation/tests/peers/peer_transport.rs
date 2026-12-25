//! The https-only rule for peers (`validate::PeerTransport`, task #288),
//! end to end: every fake peer here is plain http on loopback, and records
//! how many requests reached it, so "refused" means nothing was sent at all.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse;
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::gossip::{GossipCandidateWire, GossipTable, bootstrap_seeds};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport::{self, AllowInsecure, SecureOnly};
use gitquarry_federation::web::router;
use gitquarry_federation::{access, domain, instance_client, sister};
use gitquarry_test_support::{federation_state, send};
use gitquarry_wire::Uid;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct FakePeer {
    url: String,
    hits: Arc<AtomicUsize>,
}

impl FakePeer {
    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

/// Answers every request with a 404, or with a 307 to `redirect_to`.
async fn spawn_fake_peer(redirect_to: Option<String>) -> FakePeer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let app = axum::Router::new().fallback(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        let redirect_to = redirect_to.clone();
        async move {
            match redirect_to {
                Some(to) => (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, to)]).into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    FakePeer { url, hits }
}

fn state_with(root: &std::path::Path, transport: PeerTransport) -> Arc<FederationState> {
    Arc::new(FederationState {
        peer_transport: transport,
        ..Arc::unwrap_or_clone(federation_state(root, "http://127.0.0.1:1"))
    })
}

/// A full-access, manually linked peer stored as-is, the way one saved
/// before `http://` was refused would come back from the bucket.
async fn store_peer(state: &FederationState, name: &str, url: &str) {
    let peer = Peer {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        access_level: PeerAccessLevel::Full,
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn adding_an_http_peer_is_refused_by_default_before_it_is_dialed() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(dir.path(), SecureOnly);
    let fake = spawn_fake_peer(None).await;

    let err = domain::peer::add(
        state.backend.as_ref(),
        &state.cipher,
        "acme",
        &fake.url,
        &fake.url,
        PeerAccessLevel::Full,
        false,
        state.peer_transport,
    )
    .await
    .unwrap_err();

    assert!(err.to_string().contains("insecure peers are not allowed"), "{err:#}");
    assert_eq!(fake.hits(), 0);
    assert!(
        access::get_peer(state.backend.as_ref(), &state.cipher, "acme")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn adding_an_http_peer_goes_ahead_with_the_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(dir.path(), AllowInsecure);
    let fake = spawn_fake_peer(None).await;

    let err = domain::peer::add(
        state.backend.as_ref(),
        &state.cipher,
        "acme",
        &fake.url,
        &fake.url,
        PeerAccessLevel::Full,
        false,
        state.peer_transport,
    )
    .await
    .unwrap_err();

    // Dialed for the instance check, which the fake fails with its 404.
    assert!(err.to_string().contains("404"), "{err:#}");
    assert_eq!(fake.hits(), 1);
}

#[tokio::test]
async fn adding_an_https_peer_passes_validation_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(dir.path(), SecureOnly);

    let err = domain::peer::add(
        state.backend.as_ref(),
        &state.cipher,
        "acme",
        "https://127.0.0.1:1",
        "ssh://127.0.0.1:1",
        PeerAccessLevel::Full,
        false,
        state.peer_transport,
    )
    .await
    .unwrap_err();

    // Past the scheme check, stopped by the address one: loopback is only
    // dialed in a lab (`peer_outbound.rs`).
    let err = format!("{err:#}");
    assert!(!err.contains("insecure peers are not allowed"), "{err}");
    assert!(err.contains("loopback"), "{err}");
}

fn announce(candidate: &GossipCandidateWire) -> Request<Body> {
    let body = serde_json::json!({ "instance": candidate, "known_peers": [candidate] });
    Request::post("/_federation/gossip/announce")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}

#[tokio::test]
async fn a_gossiped_http_candidate_is_dropped_by_default_without_being_dialed() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(dir.path(), SecureOnly);
    let fake = spawn_fake_peer(None).await;
    let candidate = GossipCandidateWire {
        name: "sneaky".to_string(),
        web_base_url: fake.url.clone(),
        git_base_url: fake.url.clone(),
    };

    let page = send(&router(Arc::clone(&state)), announce(&candidate)).await;

    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(fake.hits(), 0);
    assert!(state.gossip.snapshot().is_empty());
}

#[tokio::test]
async fn a_gossiped_http_candidate_is_verified_with_the_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(dir.path(), AllowInsecure);
    let fake = spawn_fake_peer(None).await;
    let candidate = GossipCandidateWire {
        name: "lab".to_string(),
        web_base_url: fake.url.clone(),
        git_base_url: fake.url.clone(),
    };

    send(&router(Arc::clone(&state)), announce(&candidate)).await;

    assert!(fake.hits() >= 1);
}

#[tokio::test]
async fn an_http_seed_is_never_announced_to_by_default() {
    let fake = spawn_fake_peer(None).await;
    let me = GossipCandidateWire {
        name: "me".to_string(),
        web_base_url: "https://me.example".to_string(),
        git_base_url: "https://me.example".to_string(),
    };

    bootstrap_seeds(
        &Arc::new(GossipTable::default()),
        std::slice::from_ref(&fake.url),
        &me,
        SecureOnly,
    )
    .await;
    assert_eq!(fake.hits(), 0);

    bootstrap_seeds(
        &Arc::new(GossipTable::default()),
        std::slice::from_ref(&fake.url),
        &me,
        AllowInsecure,
    )
    .await;
    // The announce, which this fake refuses, and the check that it is up.
    assert_eq!(fake.hits(), 2);
}

/// A confirmed sister at `url` holding `secret`, plus a second peer to ban.
async fn store_sister(state: &FederationState, url: &str, secret: &str) {
    store_peer(state, "sis", url).await;
    store_peer(state, "spammer", "https://spammer.example").await;
    sister::confirm_after_handshake(state.backend.as_ref(), &state.cipher, "sis", secret)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_stored_http_sister_is_sent_no_ban_event_or_secret() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(dir.path(), SecureOnly);
    let fake = spawn_fake_peer(None).await;
    store_sister(&state, &fake.url, "shared-secret").await;

    assert!(
        domain::peer::ban(
            state.backend.as_ref(),
            &state.cipher,
            "spammer",
            "spam",
            "admin",
            SecureOnly
        )
        .await
        .unwrap()
    );
    assert_eq!(fake.hits(), 0);

    let sis = access::get_peer(state.backend.as_ref(), &state.cipher, "sis")
        .await
        .unwrap()
        .unwrap();
    let err = sister::reconcile_with_sister(state.backend.as_ref(), &state.cipher, &sis, "shared-secret", SecureOnly)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("insecure peers are not allowed"));
    assert_eq!(fake.hits(), 0);

    // The same setup does reach the sister once the opt-in is on, so the
    // zero above is the rule at work, not a fake nobody could reach.
    domain::peer::unban(state.backend.as_ref(), &state.cipher, "spammer", AllowInsecure)
        .await
        .unwrap();
    assert_eq!(fake.hits(), 1);
}

async fn link_credential(state: &FederationState, uid: &Uid) {
    let peer = access::get_peer(state.backend.as_ref(), &state.cipher, "acme")
        .await
        .unwrap()
        .unwrap();
    access::set_peer_credential(
        state.backend.as_ref(),
        &state.cipher,
        uid,
        &peer,
        "token_secret",
        "test",
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_remote_comment_to_a_stored_http_peer_never_leaves_this_instance() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(dir.path(), SecureOnly);
    let fake = spawn_fake_peer(None).await;
    store_peer(&state, "acme", &fake.url).await;
    let uid = Uid::new();
    link_credential(&state, &uid).await;

    let body = serde_json::json!({"peer": "acme", "repo": "acme/demo", "number": 1, "body": "hi"});
    let req = Request::post("/_remote_pulls/comment")
        .header("content-type", "application/json")
        .header("x-gitquarry-user-uid", uid.to_string())
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let page = send(&router(Arc::clone(&state)), req).await;

    assert_eq!(page.status, StatusCode::BAD_GATEWAY);
    assert!(page.body.contains("insecure peers are not allowed"), "{}", page.body);
    assert_eq!(fake.hits(), 0);
}

fn credential_lookup(uid: &Uid) -> Request<Body> {
    Request::get("/_internal-out/credential/acme")
        .header("x-gitquarry-user-uid", uid.to_string())
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn core_is_not_handed_a_credential_for_a_stored_http_peer() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(dir.path(), SecureOnly);
    store_peer(&state, "acme", "http://acme.example").await;
    let uid = Uid::new();
    link_credential(&state, &uid).await;

    let page = send(&router(Arc::clone(&state)), credential_lookup(&uid)).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    assert!(!page.body.contains("token_secret"));

    let lab = Arc::new(FederationState {
        peer_transport: AllowInsecure,
        ..FederationState::clone(&state)
    });
    let page = send(&router(lab), credential_lookup(&uid)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("token_secret"));
}

async fn peers_page(state: &Arc<FederationState>) -> String {
    let req = Request::get("/_peers")
        .header("x-gitquarry-csrf", "csrf-from-core")
        .header("x-gitquarry-user", "alice")
        .body(Body::empty())
        .unwrap();
    send(&router(Arc::clone(state)), req).await.body
}

#[tokio::test]
async fn the_peers_page_marks_a_stored_http_peer_as_refused() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(dir.path(), SecureOnly);
    store_peer(&state, "plain", "http://plain.example").await;

    let html = peers_page(&state).await;
    assert!(
        html.contains("peer uses http:// and insecure peers are not allowed"),
        "{html}"
    );
    assert!(html.contains("allow_insecure_peers"));

    let lab = Arc::new(FederationState {
        peer_transport: AllowInsecure,
        ..FederationState::clone(&state)
    });
    assert!(!peers_page(&lab).await.contains("insecure peers are not allowed"));
}

#[tokio::test]
async fn the_peers_page_does_not_mark_an_https_peer() {
    let dir = tempfile::tempdir().unwrap();
    let state = state_with(dir.path(), SecureOnly);
    store_peer(&state, "tls", "https://tls.example").await;

    assert!(!peers_page(&state).await.contains("insecure peers are not allowed"));
}

#[tokio::test]
async fn a_redirect_to_http_is_not_followed_even_with_the_opt_in() {
    let sink = spawn_fake_peer(None).await;
    let redirector = spawn_fake_peer(Some(format!("{}/_api/pulls/comment", sink.url))).await;

    assert!(
        instance_client::verify_instance(&redirector.url, AllowInsecure)
            .await
            .is_err()
    );
    let err = instance_client::post_comment(&redirector.url, "acme/demo", 1, "hi", "token_secret", AllowInsecure)
        .await
        .unwrap_err();

    assert!(format!("{err:#}").contains("redirect"), "{err:#}");
    assert_eq!(redirector.hits(), 2);
    assert_eq!(sink.hits(), 0);
}
