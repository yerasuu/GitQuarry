//! What an anonymous announce can put in the gossip table, and so what this
//! instance relays to every other one: only candidates whose git service is
//! on the host that answered at the web URL, checked before anything is
//! dialed.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::gossip::GossipCandidateWire;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A fake gitquarry instance answering `/_api/instance`, counting the hits.
async fn spawn_instance() -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let app = axum::Router::new().route(
        "/_api/instance",
        axum::routing::get(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async {
                (
                    [("content-type", "application/json")],
                    r#"{"name":"fake","version":"0.7.0"}"#,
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
