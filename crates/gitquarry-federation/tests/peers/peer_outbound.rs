//! What any outbound peer call may reach and read (finding #383): internal
//! addresses are never dialed outside the lab opt-in, a peer's answer is
//! read up to a cap, and core's per-view `peer-repos` call doesn't fetch
//! every peer's list each time.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::entities::Peer;
use gitquarry_federation::gossip::GossipCandidateWire;
use gitquarry_federation::instance_client;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport::{AllowInsecure, SecureOnly};
use gitquarry_federation::web::router;
use gitquarry_federation::{access, instance_client::MAX_PEER_RESPONSE_BYTES};
use gitquarry_test_support::{federation_state, send};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A bare TCP listener on loopback that only counts connections: any
/// attempt at all, TLS or not, shows up.
async fn spawn_counting_listener() -> (u16, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (port, accepted)
}

/// An http fake peer answering `path` with `body`, counting the hits.
async fn spawn_peer(path: &'static str, body: Vec<u8>) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let app = axum::Router::new().route(
        path,
        axum::routing::get(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            let body = body.clone();
            async move { ([("content-type", "application/json")], body) }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, hits)
}

#[tokio::test]
async fn an_internal_peer_address_is_never_dialed_by_default() {
    let (port, accepted) = spawn_counting_listener().await;
    for url in [format!("https://127.0.0.1:{port}"), format!("https://localhost:{port}")] {
        let err = instance_client::verify_instance(&url, SecureOnly).await.unwrap_err();
        assert!(format!("{err:#}").contains("loopback"), "{err:#}");
    }
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_gossiped_internal_candidate_is_not_probed() {
    let (port, accepted) = spawn_counting_listener().await;
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FederationState {
        peer_transport: SecureOnly,
        ..Arc::unwrap_or_clone(federation_state(dir.path(), "http://127.0.0.1:1"))
    });
    let candidate = GossipCandidateWire {
        name: "internal".to_string(),
        web_base_url: format!("https://127.0.0.1:{port}"),
        git_base_url: format!("https://127.0.0.1:{port}"),
    };
    let body = serde_json::json!({ "instance": candidate, "known_peers": [candidate] });
    let req = Request::post("/_federation/gossip/announce")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();

    let page = send(&router(state), req).await;

    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_oversized_peer_answer_is_refused() {
    let mut body = br#"{"name":"big","version":"0.7.0"}"#.to_vec();
    body.resize(body.len() + MAX_PEER_RESPONSE_BYTES, b' ');
    let (url, _) = spawn_peer("/_api/instance", body).await;

    let err = instance_client::verify_instance(&url, AllowInsecure).await.unwrap_err();

    assert!(format!("{err:#}").contains("more than"), "{err:#}");
}

#[tokio::test]
async fn peer_repos_are_fetched_once_for_repeated_views() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let repos = serde_json::to_vec(&serde_json::json!([{ "name": "acme/demo", "description": null }])).unwrap();
    let (url, hits) = spawn_peer("/_api/repos", repos).await;
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: url.clone(),
        git_base_url: url,
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();

    for _ in 0..3 {
        let req = Request::get("/_internal-out/peer-repos").body(Body::empty()).unwrap();
        let page = send(&router(Arc::clone(&state)), req).await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(page.body.contains("acme/demo"), "{}", page.body);
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}
