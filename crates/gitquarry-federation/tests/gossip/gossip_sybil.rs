//! What one attacker can make of gossip: an anonymous announce, or an
//! instance reached under several names, must not add up to the independent
//! sources an auto-link asks for.

use axum::http::header;
use axum::routing::get;
use gitquarry_federation::access;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::gossip::{GossipCandidateWire, run_auto_link_tick};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web;
use gitquarry_test_support::federation_state;
use gitquarry_wire::shutdown::ModuleShutdown;
use s3db::Entity;
use std::sync::{Arc, OnceLock};

/// An instance going by any name, scripted to vouch for whatever `lists` holds
/// once it is set.
struct Fake {
    url: String,
    lists: Arc<OnceLock<Vec<GossipCandidateWire>>>,
}

/// `marked` is whether the list says it holds the fake's own linked peers.
async fn spawn_fake(marked: bool) -> Fake {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let lists: Arc<OnceLock<Vec<GossipCandidateWire>>> = Arc::default();
    let served = Arc::clone(&lists);
    let json = |body: String| ([(header::CONTENT_TYPE, "application/json")], body);
    let app = axum::Router::new()
        .route(
            "/_api/instance",
            get(move || async move { json(r#"{"name":"x","version":"1"}"#.to_string()) }),
        )
        .route(
            "/_federation/gossip/peers",
            get(move || async move {
                let known_peers = served.get().cloned().unwrap_or_default();
                let mut body = serde_json::json!({ "known_peers": known_peers, "confirmed": true });
                if marked {
                    body["vouched"] = true.into();
                }
                json(body.to_string())
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Fake { url, lists }
}

fn wire(name: &str, url: &str) -> GossipCandidateWire {
    GossipCandidateWire {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
    }
}

/// A real instance, served on its own address.
async fn spawn_instance(root: &std::path::Path, name: &str) -> (Arc<FederationState>, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let state = Arc::new(FederationState {
        self_announce: Some(wire(name, &url)),
        ..Arc::unwrap_or_clone(federation_state(root, "http://127.0.0.1:1"))
    });
    let app = web::router(Arc::clone(&state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (state, url)
}

async fn store(state: &FederationState, name: &str, url: &str, banned: bool) {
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

async fn set_auto_linked(state: &FederationState, name: &str, auto_linked: bool) {
    let (peer, etag) = Peer::get(state.backend.as_ref(), &state.cipher, name).await.unwrap();
    let peer = Peer {
        auto_linked,
        ..peer.unwrap()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, etag.as_deref())
        .await
        .unwrap();
}

async fn tick(state: &FederationState, min_sources: u32) {
    run_auto_link_tick(&ModuleShutdown::default(), state, min_sources, 0).await;
}

async fn is_linked(state: &FederationState, name: &str) -> bool {
    access::get_peer(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap()
        .is_some()
}

async fn announce(to: &str, instance: &GossipCandidateWire, known_peers: &[GossipCandidateWire]) {
    let resp = reqwest::Client::new()
        .post(format!("{to}/_federation/gossip/announce"))
        .json(&serde_json::json!({ "instance": instance, "known_peers": known_peers }))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
}

/// Two linked fakes both vouching for `candidates`.
async fn link_two_sources(state: &FederationState, candidates: &[GossipCandidateWire]) {
    for name in ["source-x", "source-y"] {
        let source = spawn_fake(true).await;
        source.lists.set(candidates.to_vec()).unwrap();
        store(state, name, &source.url, false).await;
    }
}

/// B and C hear of the attacker only from A, so what they say of it is A's
/// own hearsay coming back.
#[tokio::test]
async fn one_anonymous_announce_never_comes_back_as_corroboration() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (a, a_url) = spawn_instance(dirs[0].path(), "a").await;
    let (b, b_url) = spawn_instance(dirs[1].path(), "b").await;
    let (c, c_url) = spawn_instance(dirs[2].path(), "c").await;
    for (state, others) in [
        (&a, [("b", &b_url), ("c", &c_url)]),
        (&b, [("a", &a_url), ("c", &c_url)]),
        (&c, [("a", &a_url), ("b", &b_url)]),
    ] {
        for (name, url) in others {
            store(state, name, url, false).await;
        }
    }
    let evil = spawn_fake(true).await;

    announce(&a_url, &wire("evil", &evil.url), &[]).await;
    for _ in 0..2 {
        for state in [&b, &c, &a] {
            tick(state, 2).await;
        }
    }

    for state in [&a, &b, &c] {
        assert!(!is_linked(state, "evil").await);
    }
}

#[tokio::test]
async fn a_peer_linked_under_two_names_is_one_source() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _) = spawn_instance(dir.path(), "me").await;
    let (source, candidate) = (spawn_fake(true).await, spawn_fake(true).await);
    source.lists.set(vec![wire("candidate", &candidate.url)]).unwrap();
    store(&state, "one", &source.url, false).await;
    store(&state, "two", &format!("{}/", source.url), false).await;

    tick(&state, 2).await;
    assert!(!is_linked(&state, "candidate").await);

    tick(&state, 1).await;
    assert!(is_linked(&state, "candidate").await);
}

#[tokio::test]
async fn an_instance_vouched_for_under_many_names_is_linked_once() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _) = spawn_instance(dir.path(), "me").await;
    let candidate = spawn_fake(true).await;
    link_two_sources(
        &state,
        &[wire("evil-1", &candidate.url), wire("evil-2", &candidate.url)],
    )
    .await;

    tick(&state, 2).await;
    tick(&state, 2).await;

    let linked = access::list_all_peers(state.backend.as_ref(), &state.cipher)
        .await
        .unwrap();
    assert_eq!(linked.iter().filter(|p| p.web_base_url == candidate.url).count(), 1);
}

#[tokio::test]
async fn an_instance_announced_under_many_names_takes_one_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (state, url) = spawn_instance(dir.path(), "me").await;
    let evil = spawn_fake(true).await;
    let names: Vec<_> = (0..20).map(|i| wire(&format!("evil-{i}"), &evil.url)).collect();

    announce(&url, &names[0], &names).await;

    assert_eq!(state.gossip.snapshot().len(), 1);
}

#[tokio::test]
async fn a_banned_instance_is_not_auto_linked_under_another_name() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _) = spawn_instance(dir.path(), "me").await;
    let banned = spawn_fake(true).await;
    store(&state, "banned", &banned.url, true).await;
    link_two_sources(&state, &[wire("reborn", &banned.url)]).await;

    tick(&state, 2).await;

    assert!(!is_linked(&state, "reborn").await);
}

/// Every instance that linked this one lists it.
#[tokio::test]
async fn an_instance_never_auto_links_itself() {
    let dir = tempfile::tempdir().unwrap();
    let (state, url) = spawn_instance(dir.path(), "me").await;
    link_two_sources(&state, &[wire("me-elsewhere", &url)]).await;

    tick(&state, 2).await;
    let unaware = FederationState {
        self_announce: None,
        ..FederationState::clone(&state)
    };
    tick(&unaware, 2).await;

    assert!(!is_linked(&state, "me-elsewhere").await);
}

/// What an instance from before the mark lists is its whole table, heard-only
/// entries included.
#[tokio::test]
async fn a_list_not_marked_as_linked_peers_corroborates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _) = spawn_instance(dir.path(), "me").await;
    let candidate = spawn_fake(true).await;
    for name in ["old-x", "old-y"] {
        let source = spawn_fake(false).await;
        source.lists.set(vec![wire("candidate", &candidate.url)]).unwrap();
        store(&state, name, &source.url, false).await;
    }

    tick(&state, 1).await;

    assert!(!is_linked(&state, "candidate").await);
    assert!(state.gossip.snapshot().iter().any(|c| c.name == "candidate"));
}

#[tokio::test]
async fn an_anonymous_announce_cannot_reserve_the_name_of_a_vouched_instance() {
    let dir = tempfile::tempdir().unwrap();
    let (state, url) = spawn_instance(dir.path(), "me").await;
    let (squatter, honest) = (spawn_fake(true).await, spawn_fake(true).await);
    announce(&url, &wire("honest", &squatter.url), &[]).await;
    link_two_sources(&state, &[wire("honest", &honest.url)]).await;

    tick(&state, 2).await;

    let linked = access::get_peer(state.backend.as_ref(), &state.cipher, "honest")
        .await
        .unwrap();
    assert_eq!(linked.map(|p| p.web_base_url), Some(honest.url));
}

#[tokio::test]
async fn a_threshold_of_zero_still_takes_a_linked_source() {
    let dir = tempfile::tempdir().unwrap();
    let (state, url) = spawn_instance(dir.path(), "me").await;
    let evil = spawn_fake(true).await;
    announce(&url, &wire("evil", &evil.url), &[]).await;

    tick(&state, 0).await;

    assert!(!is_linked(&state, "evil").await);
}

/// Nobody here chose an auto-linked peer: were its word enough to link the
/// next one, a few bad links would bring in as many as they like.
#[tokio::test]
async fn an_auto_linked_peer_is_not_a_source() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _) = spawn_instance(dir.path(), "me").await;
    let candidate = spawn_fake(true).await;
    link_two_sources(&state, &[wire("candidate", &candidate.url)]).await;
    set_auto_linked(&state, "source-y", true).await;

    tick(&state, 2).await;
    assert!(!is_linked(&state, "candidate").await);

    set_auto_linked(&state, "source-y", false).await;
    tick(&state, 2).await;
    assert!(is_linked(&state, "candidate").await);
}

/// Nor may it hold a name against the instance a manually linked peer lists under it.
#[tokio::test]
async fn an_auto_linked_peer_cannot_reserve_a_name() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _) = spawn_instance(dir.path(), "me").await;
    let (squatter, honest) = (spawn_fake(true).await, spawn_fake(true).await);
    let auto = spawn_fake(true).await;
    auto.lists.set(vec![wire("honest", &squatter.url)]).unwrap();
    store(&state, "auto", &auto.url, false).await;
    set_auto_linked(&state, "auto", true).await;
    tick(&state, 2).await;
    link_two_sources(&state, &[wire("honest", &honest.url)]).await;

    tick(&state, 2).await;

    let linked = access::get_peer(state.backend.as_ref(), &state.cipher, "honest")
        .await
        .unwrap();
    assert_eq!(linked.map(|p| p.web_base_url), Some(honest.url));
}
