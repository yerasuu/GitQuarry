//! Real sockets, real HTTP round-trips, no mocking — same discipline every
//! other cross-instance test in this tree follows. Covers the doc's own
//! verification bullets for section 5: transitive propagation below the
//! auto-link threshold, then a real auto-link firing once it's cleared.

use gitquarry_federation::access;
use gitquarry_federation::gossip::{GossipCandidateWire, bootstrap_seeds, run_auto_link_tick};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web;
use gitquarry_test_support::federation_state;
use std::sync::Arc;

fn test_state(root: &std::path::Path, name: &str, web_base_url: String) -> Arc<FederationState> {
    Arc::new(FederationState {
        self_announce: Some(GossipCandidateWire {
            name: name.to_string(),
            web_base_url: web_base_url.clone(),
            git_base_url: web_base_url,
        }),
        ..Arc::unwrap_or_clone(federation_state(root, "http://127.0.0.1:1"))
    })
}

/// Binds first so the real address is known before building state (the
/// self-announce needs its own address), then serves in the
/// background.
async fn spawn_instance(root: &std::path::Path, name: &str) -> Arc<FederationState> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = test_state(root, name, format!("http://{addr}"));
    let app = web::router(Arc::clone(&state));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let probe = reqwest::Client::new();
    for _ in 0..100 {
        if probe
            .get(format!("http://{addr}/_federation/gossip/peers"))
            .send()
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    state
}

fn self_info_of(state: &FederationState) -> GossipCandidateWire {
    state.self_announce.clone().unwrap()
}

#[tokio::test]
async fn gossip_propagates_transitively_without_crossing_the_auto_link_threshold() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let dir_c = tempfile::tempdir().unwrap();
    let a = spawn_instance(dir_a.path(), "instance-a").await;
    let b = spawn_instance(dir_b.path(), "instance-b").await;
    let c = spawn_instance(dir_c.path(), "instance-c").await;
    let a_url = self_info_of(&a).web_base_url.clone();

    // B and C both bootstrap against A — A now knows both directly.
    bootstrap_seeds(
        &b.gossip,
        std::slice::from_ref(&a_url),
        &self_info_of(&b),
        b.peer_transport,
    )
    .await;
    bootstrap_seeds(
        &c.gossip,
        std::slice::from_ref(&a_url),
        &self_info_of(&c),
        c.peer_transport,
    )
    .await;
    let a_known: std::collections::HashSet<String> = a.gossip.snapshot().into_iter().map(|c| c.name).collect();
    assert!(a_known.contains(&self_info_of(&b).name));
    assert!(a_known.contains(&self_info_of(&c).name));

    // B doesn't know about C yet — it only ever talked to A, once,
    // before C had announced itself.
    assert!(!b.gossip.snapshot().iter().any(|p| p.name == self_info_of(&c).name));

    // A second announce from B to A (simulating the next periodic
    // tick) picks up C transitively via A's response.
    bootstrap_seeds(&b.gossip, &[a_url], &self_info_of(&b), b.peer_transport).await;
    assert!(b.gossip.snapshot().iter().any(|p| p.name == self_info_of(&c).name));

    // Nobody auto-linked anybody: two real reports isn't enough
    // corroboration from currently-*linked* sources (nothing is linked
    // at all here yet), regardless of how the table filled up.
    assert!(
        access::list_all_peers(a.backend.as_ref(), &a.cipher)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Stores `name` as a manually linked peer of `observer`, reached at
/// `web_base_url` — pre-existing trust, the only kind auto-link counts.
async fn link_peer(observer: &FederationState, name: &str, web_base_url: &str) {
    let peer = gitquarry_federation::entities::Peer {
        name: name.to_string(),
        web_base_url: web_base_url.to_string(),
        git_base_url: web_base_url.to_string(),
        ..Default::default()
    };
    access::put_peer(observer.backend.as_ref(), &observer.cipher, &peer, None)
        .await
        .unwrap();
}

async fn tick(observer: &FederationState, min_sources: u32) {
    run_auto_link_tick(
        observer.backend.as_ref(),
        &observer.cipher,
        &observer.gossip,
        min_sources,
        0,
        observer.peer_transport,
    )
    .await;
}

async fn is_linked(observer: &FederationState, name: &str) -> bool {
    access::get_peer(observer.backend.as_ref(), &observer.cipher, name)
        .await
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn auto_link_tick_promotes_a_candidate_once_corroborated_by_enough_linked_sources() {
    let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
    let observer = spawn_instance(dirs[0].path(), "observer").await;
    let candidate = spawn_instance(dirs[1].path(), "candidate").await;
    let linked_x = spawn_instance(dirs[2].path(), "linked-x").await;
    let linked_y = spawn_instance(dirs[3].path(), "linked-y").await;
    let candidate_info = self_info_of(&candidate);

    for source in [&linked_x, &linked_y] {
        source.gossip.report(
            &candidate_info.name,
            &candidate_info.web_base_url,
            &candidate_info.git_base_url,
            None,
        );
        let info = self_info_of(source);
        link_peer(&observer, &info.name, &info.web_base_url).await;
    }

    tick(&observer, 3).await;
    assert!(!is_linked(&observer, &candidate_info.name).await);

    tick(&observer, 2).await;
    let linked = access::get_peer(observer.backend.as_ref(), &observer.cipher, &candidate_info.name)
        .await
        .unwrap();
    assert!(linked.is_some(), "candidate should have been auto-linked");
    assert_eq!(linked.unwrap().web_base_url, candidate_info.web_base_url);
}

/// An announce is anonymous, so naming a linked peer as its sender must not
/// count as that peer vouching for its `known_peers` (finding #382).
#[tokio::test]
async fn an_announce_naming_linked_peers_corroborates_nothing() {
    let dir_observer = tempfile::tempdir().unwrap();
    let dir_candidate = tempfile::tempdir().unwrap();
    let observer = spawn_instance(dir_observer.path(), "observer").await;
    let candidate = spawn_instance(dir_candidate.path(), "candidate").await;
    let candidate_info = self_info_of(&candidate);
    let observer_url = self_info_of(&observer).web_base_url;

    let client = reqwest::Client::new();
    for name in ["linked-x", "linked-y"] {
        link_peer(&observer, name, "http://127.0.0.1:1").await;
        let resp = client
            .post(format!("{observer_url}/_federation/gossip/announce"))
            .json(&serde_json::json!({
                "instance": { "name": name, "web_base_url": "http://127.0.0.1:1", "git_base_url": "http://127.0.0.1:1" },
                "known_peers": [candidate_info],
            }))
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success());
    }
    assert!(observer.gossip.snapshot().iter().any(|c| c.name == candidate_info.name));

    tick(&observer, 2).await;
    assert!(!is_linked(&observer, &candidate_info.name).await);
}

/// A banned peer stays stored but must not count as a linked source towards the auto-link threshold.
#[tokio::test]
async fn auto_link_tick_ignores_banned_peers_as_sources() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let observer = spawn_instance(dirs[0].path(), "observer").await;
    let candidate = spawn_instance(dirs[1].path(), "candidate").await;
    let linked_x = spawn_instance(dirs[2].path(), "linked-x").await;
    let candidate_info = self_info_of(&candidate);

    for reporter in ["linked-x", "banned-y"] {
        observer.gossip.report(
            &candidate_info.name,
            &candidate_info.web_base_url,
            &candidate_info.git_base_url,
            Some(reporter),
        );
    }
    let info = self_info_of(&linked_x);
    link_peer(&observer, "linked-x", &info.web_base_url).await;
    let banned = gitquarry_federation::entities::Peer {
        name: "banned-y".to_string(),
        web_base_url: "http://127.0.0.1:1".to_string(),
        git_base_url: "http://127.0.0.1:1".to_string(),
        banned: true,
        ..Default::default()
    };
    access::put_peer(observer.backend.as_ref(), &observer.cipher, &banned, None)
        .await
        .unwrap();

    tick(&observer, 2).await;
    assert!(!is_linked(&observer, &candidate_info.name).await);
}
