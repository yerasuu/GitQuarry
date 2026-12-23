//! Ending a sister relationship: a banned sister can be cut loose without
//! unbanning it, and nothing it banned here outlives the relationship.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::access;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::sister::{self, BanAction, BanEventWire};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_federation::web::router;
use gitquarry_test_support::{Page, federation_state, send};
use gitquarry_wire::shutdown::ModuleShutdown;
use std::sync::Arc;
use std::time::Duration;

async fn link(state: &FederationState, name: &str) {
    let peer = Peer {
        name: name.to_string(),
        web_base_url: "http://127.0.0.1:1".to_string(),
        git_base_url: "http://127.0.0.1:1".to_string(),
        ..Default::default()
    };
    access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

async fn make_sister(state: &FederationState, name: &str) {
    link(state, name).await;
    sister::request(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap();
    sister::confirm_after_handshake(state.backend.as_ref(), &state.cipher, name, &format!("secret-{name}"))
        .await
        .unwrap();
}

async fn get(state: &FederationState, name: &str) -> Option<Peer> {
    access::get_peer(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap()
}

async fn is_banned(state: &FederationState, name: &str) -> bool {
    get(state, name).await.is_some_and(|p| p.banned)
}

async fn sister_bans(state: &FederationState, sister_name: &str, peer_name: &str) {
    let event = BanEventWire {
        peer_name: peer_name.to_string(),
        git_base_url: format!("https://{peer_name}.example"),
        web_base_url: None,
        action: BanAction::Ban,
        reason: Some("abuse".to_string()),
        banned_by: "bob".to_string(),
        banned_at: None,
    };
    sister::apply_ban_event(state.backend.as_ref(), &state.cipher, sister_name, &event)
        .await
        .unwrap();
}

async fn peers_action(state: &Arc<FederationState>, action: &str, name: &str) -> String {
    let req = Request::post("/_peers")
        .header("x-gitquarry-user", "alice")
        .header("x-gitquarry-csrf", "csrf-from-core")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "csrf=csrf-from-core&action={action}&name={name}&reason=abuse"
        )))
        .unwrap();
    let page = send(&router(Arc::clone(state)), req).await;
    assert_eq!(page.status, StatusCode::OK);
    page.body
}

async fn pull_bans(state: &Arc<FederationState>, secret: &str) -> Page {
    let req = Request::get("/_federation/sister/bans")
        .header("authorization", format!("Bearer {secret}"))
        .body(Body::empty())
        .unwrap();
    send(&router(Arc::clone(state)), req).await
}

#[tokio::test]
async fn a_banned_sister_can_be_cut_loose_and_deleted_without_the_sync_resuming() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    make_sister(&state, "sis").await;
    link(&state, "acme").await;
    sister_bans(&state, "sis", "acme").await;
    sister_bans(&state, "sis", "stranger").await;
    peers_action(&state, "ban_peer", "sis").await;

    let page = peers_action(&state, "delete_peer", "sis").await;
    assert!(page.contains("end its sister status"), "{page}");
    assert!(page.contains("value=\"end_sister\""), "{page}");
    peers_action(&state, "end_sister", "sis").await;

    let sis = get(&state, "sis").await.unwrap();
    assert!(sis.banned && !sis.sister_confirmed && !sis.sister_requested);
    assert!(!is_banned(&state, "acme").await);
    assert!(get(&state, "stranger").await.is_none());

    peers_action(&state, "unban_peer", "sis").await;
    assert_eq!(pull_bans(&state, "secret-sis").await.status, StatusCode::UNAUTHORIZED);
    peers_action(&state, "delete_peer", "sis").await;
    assert!(get(&state, "sis").await.is_none());
}

#[tokio::test]
async fn a_pending_sister_request_can_be_withdrawn() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    link(&state, "acme").await;
    let staged = sister::request(state.backend.as_ref(), &state.cipher, "acme")
        .await
        .unwrap();

    let page = peers_action(&state, "end_sister", "acme").await;

    assert!(page.contains("value=\"request_sister\""), "{page}");
    assert!(
        !sister::verify_staged_secret(state.backend.as_ref(), &state.cipher, "acme", &staged)
            .await
            .unwrap()
    );
}

async fn one_reconcile_tick(state: &FederationState) {
    let shutdown = ModuleShutdown::default();
    let tick = tokio::spawn(sister::run_periodic_reconcile_tick(
        shutdown.clone(),
        Arc::clone(&state.backend),
        Arc::clone(&state.cipher),
        3600,
        AllowInsecure,
    ));
    // The first one comes at once.
    tokio::time::sleep(Duration::from_millis(500)).await;
    shutdown.begin_drain();
    tick.await.unwrap();
}

/// What versions that didn't lift a deleted sister's bans left behind.
#[tokio::test]
async fn bans_of_a_sister_that_is_gone_are_lifted() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    for name in ["acme", "own", "relinked", "kept"] {
        link(&state, name).await;
    }
    for name in ["sis", "banned-sis"] {
        make_sister(&state, name).await;
    }
    sister_bans(&state, "deleted-sis", "acme").await;
    sister_bans(&state, "deleted-sis", "stranger").await;
    sister_bans(&state, "relinked", "other").await;
    sister_bans(&state, "sis", "kept").await;
    sister_bans(&state, "banned-sis", "kept-too").await;
    peers_action(&state, "ban_peer", "own").await;
    peers_action(&state, "ban_peer", "banned-sis").await;

    one_reconcile_tick(&state).await;

    assert!(!is_banned(&state, "acme").await);
    assert!(get(&state, "stranger").await.is_none());
    assert!(get(&state, "other").await.is_none(), "its sister is only a peer now");
    for name in ["own", "kept", "kept-too", "banned-sis"] {
        assert!(is_banned(&state, name).await, "{name}");
    }
}
