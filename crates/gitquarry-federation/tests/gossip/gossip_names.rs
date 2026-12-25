//! An announced name is only the announcer's word for it: the instance at the
//! announced URL has to go by it, or anyone could file one instance under
//! another's name, or take a name before its owner turns up (CWE-290).

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use gitquarry_federation::gossip::GossipCandidateWire;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use std::sync::Arc;

fn wire(name: &str, url: &str) -> GossipCandidateWire {
    GossipCandidateWire {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
    }
}

/// A real instance going by `name`, served on its own address.
async fn spawn_instance(root: &std::path::Path, name: &str) -> (Arc<FederationState>, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let state = Arc::new(FederationState {
        self_announce: Some(wire(name, &url)),
        ..Arc::unwrap_or_clone(federation_state(root, "http://127.0.0.1:1"))
    });
    let app = router(Arc::clone(&state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (state, url)
}

async fn announce(state: &Arc<FederationState>, instance: &GossipCandidateWire) {
    let body = serde_json::json!({ "instance": instance, "known_peers": [] });
    let req = Request::post("/_federation/gossip/announce")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    assert_eq!(send(&router(Arc::clone(state)), req).await.status, StatusCode::OK);
}

fn known(state: &FederationState) -> Vec<(String, String)> {
    let table = state.gossip.snapshot();
    table.into_iter().map(|c| (c.name, c.web_base_url)).collect()
}

#[tokio::test]
async fn a_name_is_not_taken_by_an_instance_that_goes_by_another() {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let (state, _) = spawn_instance(dirs[0].path(), "me").await;
    let (_other, other_url) = spawn_instance(dirs[1].path(), "other").await;
    let (_acme, acme_url) = spawn_instance(dirs[2].path(), "acme").await;

    announce(&state, &wire("acme", &other_url)).await;
    assert!(known(&state).is_empty());

    // The refusal says nothing about the instance itself, which still gets in as what it is.
    announce(&state, &wire("other", &other_url)).await;
    announce(&state, &wire("acme", &acme_url)).await;
    let mut known = known(&state);
    known.sort();
    assert_eq!(
        known,
        [("acme".to_string(), acme_url), ("other".to_string(), other_url)]
    );
}

/// Another host name for the same server is not a second instance.
#[tokio::test]
async fn a_name_is_only_confirmed_for_the_instances_own_url() {
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let (state, _) = spawn_instance(dirs[0].path(), "me").await;
    let (_acme, acme_url) = spawn_instance(dirs[1].path(), "acme").await;

    announce(&state, &wire("acme", &acme_url.replace("127.0.0.1", "localhost"))).await;

    assert!(known(&state).is_empty());
}

/// One from before the question answers it with its list.
#[tokio::test]
async fn an_instance_that_cannot_confirm_its_name_is_not_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _) = spawn_instance(dir.path(), "me").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let json = |body: &'static str| ([(header::CONTENT_TYPE, "application/json")], body);
    let app = axum::Router::new()
        .route(
            "/_api/instance",
            get(move || async move { json(r#"{"name":"old","version":"0.7.0"}"#) }),
        )
        .route(
            "/_federation/gossip/peers",
            get(move || async move { json(r#"{"known_peers":[]}"#) }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    announce(&state, &wire("old", &url)).await;

    assert!(known(&state).is_empty());
}
