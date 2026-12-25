//! Core sends whatever `/_internal-out/credential/{peer}` hands it to that
//! peer's `/_api/pulls*`, so the lookup is the gate: only a peer the PR
//! proxy may talk to (not banned, `Full`) ever gets a user's secret
//! (FED-E-010, FED-E-011).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_federation::web::router;
use gitquarry_federation::{access, domain};
use gitquarry_test_support::{federation_state, send};
use gitquarry_wire::Uid;
use std::sync::Arc;

const SECRET: &str = "secret_for_acme";

async fn linked_with_credential(state: &FederationState, level: PeerAccessLevel, uid: &Uid) {
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: "http://127.0.0.1:1".to_string(),
        git_base_url: "http://127.0.0.1:1".to_string(),
        access_level: level,
        link_id: "link-1".to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
    access::set_peer_credential(state.backend.as_ref(), &state.cipher, uid, &peer, SECRET, "test")
        .await
        .unwrap();
}

async fn lookup(state: &Arc<FederationState>, uid: &Uid) -> (StatusCode, String) {
    let req = Request::get("/_internal-out/credential/acme")
        .header("x-gitquarry-user-uid", uid.to_string())
        .body(Body::empty())
        .unwrap();
    let page = send(&router(Arc::clone(state)), req).await;
    (page.status, page.body)
}

#[tokio::test]
async fn a_full_peer_gets_the_viewers_credential() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let uid = Uid::new();
    linked_with_credential(&state, PeerAccessLevel::Full, &uid).await;

    let (status, body) = lookup(&state, &uid).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(SECRET), "{body}");
}

#[tokio::test]
async fn a_peer_below_full_never_gets_the_credential() {
    for level in [PeerAccessLevel::BrowseOnly, PeerAccessLevel::BrowseAndFork] {
        let dir = tempfile::tempdir().unwrap();
        let state = federation_state(dir.path(), "http://127.0.0.1:1");
        let uid = Uid::new();
        linked_with_credential(&state, level, &uid).await;

        let (status, body) = lookup(&state, &uid).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{level:?}");
        assert!(!body.contains(SECRET), "{level:?}: {body}");
    }
}

#[tokio::test]
async fn a_banned_peer_never_gets_the_credential_even_at_full() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let uid = Uid::new();
    linked_with_credential(&state, PeerAccessLevel::Full, &uid).await;
    assert!(
        domain::peer::ban(
            state.backend.as_ref(),
            &state.cipher,
            "acme",
            "spam",
            "admin",
            AllowInsecure
        )
        .await
        .unwrap()
    );

    let (status, body) = lookup(&state, &uid).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!body.contains(SECRET), "{body}");
}
