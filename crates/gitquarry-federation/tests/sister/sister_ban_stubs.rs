//! How far a sister's bans reach and what they leave behind: they aren't
//! passed on to other sisters, a lifted ban leaves no peer nobody linked, and
//! deleting the sister lifts what it banned here.

use axum::body::Body;
use axum::http::Request;
use gitquarry_federation::access;
use gitquarry_federation::domain::peer;
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::sister::{self, BanAction, BanEventWire, SisterBanEntry};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use std::sync::Arc;

async fn link(state: &FederationState, name: &str, url: &str) {
    let peer = Peer {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

/// A confirmed sister named `name`, sharing the secret `secret-<name>`.
async fn make_sister(state: &FederationState, name: &str, url: &str) -> Peer {
    link(state, name, url).await;
    sister::request(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap();
    sister::confirm_after_handshake(state.backend.as_ref(), &state.cipher, name, &format!("secret-{name}"))
        .await
        .unwrap();
    get(state, name).await.unwrap()
}

async fn get(state: &FederationState, name: &str) -> Option<Peer> {
    access::get_peer(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap()
}

async fn is_banned(state: &FederationState, name: &str) -> bool {
    get(state, name).await.is_some_and(|p| p.banned)
}

async fn event(state: &FederationState, sister_name: &str, peer_name: &str, action: BanAction) {
    let event = BanEventWire {
        peer_name: peer_name.to_string(),
        git_base_url: format!("https://{peer_name}.example"),
        web_base_url: None,
        action,
        reason: Some("abuse".to_string()),
        banned_by: "bob".to_string(),
        banned_at: None,
    };
    sister::apply_ban_event(state.backend.as_ref(), &state.cipher, sister_name, &event)
        .await
        .unwrap();
}

async fn unban(state: &FederationState, name: &str) {
    assert!(
        peer::unban(state.backend.as_ref(), &state.cipher, name, AllowInsecure)
            .await
            .unwrap()
    );
}

async fn listed(state: &FederationState) -> Vec<String> {
    let peers = access::list_all_peers(state.backend.as_ref(), &state.cipher)
        .await
        .unwrap();
    peers.into_iter().map(|p| p.name).collect()
}

async fn body(state: &Arc<FederationState>, req: axum::http::request::Builder) -> String {
    send(&router(Arc::clone(state)), req.body(Body::empty()).unwrap())
        .await
        .body
}

async fn peers_page(state: &Arc<FederationState>) -> String {
    let req = Request::get("/_peers")
        .header("x-gitquarry-user", "alice")
        .header("x-gitquarry-csrf", "csrf-from-core");
    body(state, req).await
}

/// An instance another one can link, whose sister ban list is empty.
async fn spawn_instance() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let json =
        |body: &'static str| axum::routing::get(move || async move { ([("content-type", "application/json")], body) });
    let app = axum::Router::new()
        .route(
            "/_api/instance",
            json(r#"{"name":"x","version":"0.7.0","total_bans_issued":0}"#),
        )
        .route("/_federation/sister/bans", json("[]"));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test]
async fn a_ban_learned_from_a_sister_is_not_passed_on_to_another() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    make_sister(&state, "sis-a", "http://127.0.0.1:1").await;
    make_sister(&state, "sis-b", "http://127.0.0.1:1").await;
    event(&state, "sis-a", "victim", BanAction::Ban).await;
    link(&state, "spammer", "https://spammer.example").await;
    peer::ban(
        state.backend.as_ref(),
        &state.cipher,
        "spammer",
        "spam",
        "admin",
        AllowInsecure,
    )
    .await
    .unwrap();

    let req = Request::get("/_federation/sister/bans").header("authorization", "Bearer secret-sis-b");
    let list: Vec<SisterBanEntry> = serde_json::from_str(&body(&state, req).await).unwrap();
    let names: Vec<&str> = list.iter().map(|b| b.peer_name.as_str()).collect();
    assert_eq!(names, ["spammer"]);
}

#[tokio::test]
async fn a_ban_the_sister_lifts_leaves_no_peer_nobody_linked() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let sis = make_sister(&state, "sis", &spawn_instance().await).await;
    link(&state, "linked", "https://linked.example").await;
    for name in ["pushed", "pulled", "linked"] {
        event(&state, "sis", name, BanAction::Ban).await;
        assert!(is_banned(&state, name).await);
    }

    event(&state, "sis", "pushed", BanAction::Unban).await;
    assert!(get(&state, "pushed").await.is_none());

    sister::reconcile_with_sister(state.backend.as_ref(), &state.cipher, &sis, "secret-sis", AllowInsecure)
        .await
        .unwrap();
    assert!(get(&state, "pulled").await.is_none());
    assert_eq!(listed(&state).await, ["linked", "sis"]);
    assert!(!is_banned(&state, "linked").await);
    assert!(!peers_page(&state).await.contains("pulled"));
}

/// The local unban sticks for a name nobody linked too, which takes a record
/// of it; that record is not a peer to call or show as linked.
#[tokio::test]
async fn a_local_unban_of_an_unlinked_name_sticks_without_making_it_a_peer() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    event(&state, "sis", "stranger", BanAction::Ban).await;
    unban(&state, "stranger").await;

    event(&state, "sis", "stranger", BanAction::Ban).await;
    assert!(!is_banned(&state, "stranger").await);
    assert!(listed(&state).await.is_empty());
    assert_eq!(body(&state, Request::get("/_internal-out/peers")).await, "[]");
    assert_eq!(body(&state, Request::get("/_internal-out/peer-repos")).await, "[]");
    assert_eq!(
        body(&state, Request::get("/_internal-out/peer/stranger")).await,
        "no such peer"
    );

    // The admin sees it, and deleting it follows the sisters again.
    let page = peers_page(&state).await;
    assert!(page.contains("stranger"), "{page}");
    assert!(!page.contains("set_access_level"), "{page}");
    peer::delete(state.backend.as_ref(), &state.cipher, "stranger")
        .await
        .unwrap();
    assert!(!peers_page(&state).await.contains("stranger"));
    event(&state, "sis", "stranger", BanAction::Ban).await;
    assert!(is_banned(&state, "stranger").await);
}

async fn add(state: &FederationState, name: &str, url: &str, auto_linked: bool) -> bool {
    peer::add(
        state.backend.as_ref(),
        &state.cipher,
        name,
        url,
        url,
        PeerAccessLevel::BrowseOnly,
        auto_linked,
        AllowInsecure,
    )
    .await
    .unwrap()
    .is_some()
}

#[tokio::test]
async fn an_unbanned_name_can_be_linked_and_gossip_doing_it_keeps_the_unban() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    for name in ["by-admin", "by-gossip"] {
        let url = spawn_instance().await;
        event(&state, "sis", name, BanAction::Ban).await;
        unban(&state, name).await;
        assert!(add(&state, name, &url, name == "by-gossip").await, "{name}");
        assert!(
            !add(&state, name, &url, false).await,
            "{name} was linked over a live link"
        );
        event(&state, "sis", name, BanAction::Ban).await;
    }
    assert!(is_banned(&state, "by-admin").await);
    assert!(!is_banned(&state, "by-gossip").await);
}

#[tokio::test]
async fn deleting_a_sister_lifts_its_bans_and_no_others() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    make_sister(&state, "sis", "http://127.0.0.1:1").await;
    for name in ["acme", "own"] {
        link(&state, name, &format!("https://{name}.example")).await;
    }
    peer::ban(
        state.backend.as_ref(),
        &state.cipher,
        "own",
        "spam",
        "admin",
        AllowInsecure,
    )
    .await
    .unwrap();
    event(&state, "sis", "acme", BanAction::Ban).await;
    event(&state, "sis", "stranger", BanAction::Ban).await;
    event(&state, "other-sis", "elsewhere", BanAction::Ban).await;

    peer::delete(state.backend.as_ref(), &state.cipher, "sis")
        .await
        .unwrap();

    let acme = get(&state, "acme").await.unwrap();
    assert!(!acme.banned);
    assert_eq!(acme.access_level, PeerAccessLevel::BrowseOnly);
    assert_eq!(acme.synced_from_sister, None);
    assert!(is_banned(&state, "own").await);
    assert!(is_banned(&state, "elsewhere").await);
    assert_eq!(listed(&state).await, ["acme", "elsewhere", "own"]);
}

#[tokio::test]
async fn the_peers_page_says_that_sisters_bans_of_a_linked_peer_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    link(&state, "acme", "https://acme.example").await;
    let note = "sisters' bans for it are ignored";
    event(&state, "sis", "acme", BanAction::Ban).await;
    assert!(!peers_page(&state).await.contains(note));

    unban(&state, "acme").await;

    let page = peers_page(&state).await;
    assert!(page.contains(note), "{page}");
    assert!(page.contains("set_access_level"), "{page}");
}
