//! What an anonymous announce can put in the gossip table, and so what this
//! instance relays to every other one: only candidates whose git service is
//! on the host that answered at the web URL, checked before anything is
//! dialed.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::access;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::gossip::GossipCandidateWire;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use gitquarry_wire::shutdown::ModuleShutdown;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A fake gitquarry instance going by any name, counting the hits.
async fn spawn_instance() -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let app = axum::Router::new().route(
        "/_federation/gossip/peers",
        axum::routing::get(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async {
                (
                    [("content-type", "application/json")],
                    r#"{"known_peers":[],"confirmed":true}"#,
                )
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, hits)
}

fn announce(instance: &GossipCandidateWire, known_peers: &[GossipCandidateWire]) -> Request<Body> {
    let body = serde_json::json!({ "instance": instance, "known_peers": known_peers });
    Request::post("/_federation/gossip/announce")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}

fn candidate(name: &str, web_base_url: &str, git_base_url: &str) -> GossipCandidateWire {
    GossipCandidateWire {
        name: name.to_string(),
        web_base_url: web_base_url.to_string(),
        git_base_url: git_base_url.to_string(),
    }
}

#[tokio::test]
async fn an_announced_candidate_with_its_git_elsewhere_is_neither_dialed_nor_relayed() {
    let (url, hits) = spawn_instance().await;
    let port = url.rsplit(':').next().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let split = candidate("split", &url, &format!("http://localhost:{port}"));

    let page = send(
        &router(Arc::clone(&state)),
        announce(&split, std::slice::from_ref(&split)),
    )
    .await;

    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert!(state.gossip.snapshot().is_empty());
}

#[tokio::test]
async fn an_announced_candidate_on_one_host_is_still_verified_and_relayed() {
    let (url, hits) = spawn_instance().await;
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let honest = candidate("honest", &url, &url);

    let page = send(&router(Arc::clone(&state)), announce(&honest, &[])).await;

    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(state.gossip.snapshot().len(), 1);
}

async fn known_peers(state: &Arc<FederationState>, req: Request<Body>) -> Vec<GossipCandidateWire> {
    let page = send(&router(Arc::clone(state)), req).await;
    assert_eq!(page.status, StatusCode::OK);
    let mut answer: serde_json::Value = serde_json::from_str(&page.body).unwrap();
    serde_json::from_value(answer["known_peers"].take()).unwrap()
}

#[tokio::test]
async fn what_is_relayed_to_another_instance_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    for i in 0..200 {
        let url = format!("https://c{i}.example");
        state.gossip.report(&format!("c{i}"), &url, &url, None);
        store_peer(&state, &format!("p{i}"), &url, false).await;
    }
    let undialed = candidate("x", "https://x.example", "https://elsewhere.example");

    assert_eq!(known_peers(&state, announce(&undialed, &[])).await.len(), 64);
    let list = Request::get("/_federation/gossip/peers").body(Body::empty()).unwrap();
    assert_eq!(known_peers(&state, list).await.len(), 64);
}

/// Other instances take this list as this one's word for what is on it.
#[tokio::test]
async fn the_peer_list_holds_linked_peers_only() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    state
        .gossip
        .report("heard", "https://heard.example", "https://heard.example", None);
    store_peer(&state, "linked", "https://linked.example", false).await;
    store_peer(&state, "banned", "https://banned.example", true).await;

    let list = Request::get("/_federation/gossip/peers").body(Body::empty()).unwrap();
    let names: Vec<_> = known_peers(&state, list).await.into_iter().map(|c| c.name).collect();

    assert_eq!(names, ["linked"]);
}

/// A seed answering an announce with far more candidates than it may make
/// this instance dial.
async fn spawn_flooding_seed(instance_url: &str, count: usize) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let known_peers: Vec<GossipCandidateWire> = (0..count)
        .map(|i| candidate(&format!("c{i}"), instance_url, instance_url))
        .collect();
    let body = serde_json::to_vec(&serde_json::json!({ "known_peers": known_peers })).unwrap();
    let app = axum::Router::new().route(
        "/_federation/gossip/announce",
        axum::routing::post(move || {
            let body = body.clone();
            async move { ([("content-type", "application/json")], body) }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test]
async fn a_seed_answer_is_verified_only_up_to_the_relay_bound() {
    let (instance_url, hits) = spawn_instance().await;
    let seed = spawn_flooding_seed(&instance_url, 150).await;
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let me = candidate("me", "http://127.0.0.1:1", "http://127.0.0.1:1");

    gitquarry_federation::gossip::bootstrap_seeds(&state.gossip, &[seed], &me, state.peer_transport).await;

    assert!(
        hits.load(Ordering::SeqCst) <= 64,
        "{} dials",
        hits.load(Ordering::SeqCst)
    );
}

async fn store_peer(state: &FederationState, name: &str, url: &str, banned: bool) {
    let peer = Peer {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        banned,
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_entry_named_like_a_stored_peer_is_held_to_that_peer() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    store_peer(&state, "b", "http://127.0.0.1:1", false).await;
    store_peer(&state, "gone", "http://127.0.0.1:2", true).await;
    state
        .gossip
        .report("b", "https://squatter.example", "https://squatter.example", None);
    state
        .gossip
        .report("gone", "https://gone.example", "https://gone.example", None);

    gitquarry_federation::gossip::run_auto_link_tick(&ModuleShutdown::default(), &state, 3, 0).await;

    let snap = state.gossip.snapshot();
    assert_eq!(snap.len(), 1, "{snap:?}");
    assert_eq!(snap[0].name, "b");
    assert_eq!(snap[0].web_base_url, "http://127.0.0.1:1");
    assert_eq!(snap[0].git_base_url, "http://127.0.0.1:1");
}
