//! A ban is of an instance, not of the name it had: the same host and port
//! can't come back under another one, and is never linked twice.

use axum::body::Body;
use axum::http::{Request, header};
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::gossip::{GossipCandidateWire, run_auto_link_tick};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_federation::web::router;
use gitquarry_federation::{access, domain, sister};
use gitquarry_test_support::{Page, federation_state, send};
use gitquarry_wire::shutdown::ModuleShutdown;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// An instance that says yes to whatever it is asked, vouches for `lists`, and
/// counts the requests it gets.
struct Fake {
    url: String,
    hits: Arc<AtomicUsize>,
}

impl Fake {
    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

async fn spawn_fake(lists: Vec<GossipCandidateWire>) -> Fake {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&hits);
    let body = serde_json::json!({
        "name": "x", "version": "1", "ok": true, "known_peers": lists, "vouched": true, "confirmed": true,
    })
    .to_string();
    let app = axum::Router::new().fallback(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        let body = body.clone();
        async move { ([(header::CONTENT_TYPE, "application/json")], body) }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Fake { url, hits }
}

fn wire(name: &str, url: &str) -> GossipCandidateWire {
    GossipCandidateWire {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
    }
}

fn instance(root: &std::path::Path) -> Arc<FederationState> {
    Arc::new(FederationState {
        self_announce: Some(wire("me", "http://127.0.0.1:1")),
        ..Arc::unwrap_or_clone(federation_state(root, "http://127.0.0.1:1"))
    })
}

/// Stored as it is, the way a version that allowed two names for one address left it.
async fn store(state: &FederationState, name: &str, url: &str) {
    let peer = Peer {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        ..Default::default()
    };
    access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

async fn ban(state: &FederationState, name: &str) {
    let banned = domain::peer::ban(
        state.backend.as_ref(),
        &state.cipher,
        name,
        "spam",
        "alice",
        AllowInsecure,
    )
    .await
    .unwrap();
    assert!(banned);
}

async fn get(state: &FederationState, name: &str) -> Option<Peer> {
    access::get_peer(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap()
}

async fn peers_action(state: &Arc<FederationState>, action: &str, name: &str, url: &str) -> Page {
    let req = Request::post("/_peers")
        .header("x-gitquarry-user", "alice")
        .header("x-gitquarry-csrf", "csrf-from-core")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "action={action}&name={name}&web_base_url={url}&git_base_url={url}"
        )))
        .unwrap();
    send(&router(Arc::clone(state)), req).await
}

#[tokio::test]
async fn a_banned_address_is_not_linked_by_hand_under_another_name_until_unbanned() {
    let dir = tempfile::tempdir().unwrap();
    let state = instance(dir.path());
    let evil = spawn_fake(Vec::new()).await;
    store(&state, "old", &evil.url).await;
    ban(&state, "old").await;

    let other_spelling = format!("{}/ui/", evil.url);
    for url in [&evil.url, &other_spelling] {
        let page = peers_action(&state, "add_peer", "reborn", url).await.body;
        assert!(
            page.contains("&#39;old&#39;") && page.contains("unban it first"),
            "{page}"
        );
        assert!(get(&state, "reborn").await.is_none());
    }
    assert_eq!(evil.hits(), 0);

    peers_action(&state, "unban_peer", "old", "").await;
    peers_action(&state, "delete_peer", "old", "").await;
    peers_action(&state, "add_peer", "reborn", &evil.url).await;
    assert!(get(&state, "reborn").await.is_some());
}

/// The ban may land after the auto-link tick listed the peers.
#[tokio::test]
async fn an_auto_link_checks_the_address_against_the_bans_as_it_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let state = instance(dir.path());
    let evil = spawn_fake(Vec::new()).await;
    store(&state, "old", &evil.url).await;
    ban(&state, "old").await;

    let linked = domain::peer::add(
        state.backend.as_ref(),
        &state.cipher,
        "reborn",
        &evil.url,
        &evil.url,
        PeerAccessLevel::BrowseOnly,
        true,
        AllowInsecure,
    )
    .await;

    assert!(linked.is_err());
    assert!(get(&state, "reborn").await.is_none());
}

/// What an admin does when a peer changes its `instance_name`.
#[tokio::test]
async fn a_renamed_instance_is_linked_again_only_once_its_old_link_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let state = instance(dir.path());
    let peer = spawn_fake(Vec::new()).await;
    peers_action(&state, "add_peer", "bucket-name", &peer.url).await;
    assert!(get(&state, "bucket-name").await.is_some());

    let page = peers_action(&state, "add_peer", "instance-name", &peer.url).await.body;
    assert!(page.contains("already linked as &#39;bucket-name&#39;"), "{page}");
    assert!(get(&state, "instance-name").await.is_none());

    peers_action(&state, "delete_peer", "bucket-name", "").await;
    peers_action(&state, "add_peer", "instance-name", &peer.url).await;
    assert!(get(&state, "instance-name").await.is_some());
}

#[tokio::test]
async fn an_announce_of_a_banned_address_is_neither_dialed_nor_kept() {
    let dir = tempfile::tempdir().unwrap();
    let state = instance(dir.path());
    let (evil, honest) = (spawn_fake(Vec::new()).await, spawn_fake(Vec::new()).await);
    store(&state, "old", &evil.url).await;
    ban(&state, "old").await;

    let body = serde_json::json!({
        "instance": wire("reborn", &evil.url),
        "known_peers": [wire("reborn-too", &evil.url), wire("honest", &honest.url)],
    });
    let req = Request::post("/_federation/gossip/announce")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    assert!(send(&router(Arc::clone(&state)), req).await.status.is_success());

    let known: Vec<_> = state.gossip.snapshot().into_iter().map(|c| c.name).collect();
    assert_eq!(known, ["honest"]);
    assert_eq!(evil.hits(), 0);
}

#[tokio::test]
async fn a_peer_at_a_banned_address_vouches_for_nobody_and_is_not_vouched_for() {
    let dir = tempfile::tempdir().unwrap();
    let state = instance(dir.path());
    let candidate = spawn_fake(Vec::new()).await;
    let evil = spawn_fake(vec![wire("candidate", &candidate.url)]).await;
    store(&state, "old", &evil.url).await;
    store(&state, "duplicate", &evil.url).await;
    ban(&state, "old").await;

    run_auto_link_tick(&ModuleShutdown::default(), &state, 1, 0).await;
    assert!(get(&state, "candidate").await.is_none());
    assert_eq!(evil.hits(), 0);

    let req = Request::get("/_federation/gossip/peers").body(Body::empty()).unwrap();
    let page = send(&router(Arc::clone(&state)), req).await.body;
    assert!(!page.contains("duplicate"), "{page}");
}

#[tokio::test]
async fn a_peer_at_a_banned_address_completes_no_sister_handshake() {
    let dir = tempfile::tempdir().unwrap();
    let state = instance(dir.path());
    let (backend, cipher) = (state.backend.as_ref(), state.cipher.as_ref());
    let evil = spawn_fake(Vec::new()).await;
    store(&state, "old", &evil.url).await;
    store(&state, "duplicate", &evil.url).await;
    let staged = sister::request(backend, cipher, "duplicate").await.unwrap();
    assert!(
        sister::verify_staged_secret(backend, cipher, "duplicate", &staged)
            .await
            .unwrap()
    );
    ban(&state, "old").await;

    assert!(
        !sister::verify_staged_secret(backend, cipher, "duplicate", &staged)
            .await
            .unwrap()
    );
    assert!(
        !sister::receive_handshake(backend, cipher, "me", "duplicate", "theirs", AllowInsecure)
            .await
            .unwrap()
    );
    assert!(
        sister::confirm_after_handshake(backend, cipher, "duplicate", &staged)
            .await
            .is_err()
    );
    let refused = sister::request(backend, cipher, "duplicate").await.unwrap_err();
    assert!(refused.to_string().contains("'old'"), "{refused}");
    assert!(!get(&state, "duplicate").await.unwrap().sister_confirmed);
    assert_eq!(evil.hits(), 0);
}
