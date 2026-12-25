//! What this process keeps in memory about its peers doesn't outlive a change
//! it made to one itself, and never decides what a banned peer may do.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_federation::entities::Peer;
use gitquarry_federation::gossip::{GossipCandidateWire, run_periodic_tick};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_federation::web::router;
use gitquarry_federation::{access, domain, sister};
use gitquarry_test_support::{federation_state, send};
use gitquarry_wire::shutdown::ModuleShutdown;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const SECRET: &str = "shared-secret";

/// An instance that answers everything with `body`, counting the requests.
async fn spawn_fake(body: Value) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&hits);
    let app = axum::Router::new().fallback(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        let body = body.to_string();
        async move { ([(header::CONTENT_TYPE, "application/json")], body) }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, hits)
}

async fn link(state: &FederationState, name: &str, url: &str, rate_limit_override: Option<u32>) {
    let peer = Peer {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        rate_limit_override,
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

async fn make_sister(state: &FederationState, name: &str, url: &str) {
    link(state, name, url, None).await;
    sister::request(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap();
    sister::confirm_after_handshake(state.backend.as_ref(), &state.cipher, name, SECRET)
        .await
        .unwrap();
}

/// The names this instance vouches for to others.
async fn vouched(state: &Arc<FederationState>) -> Vec<String> {
    let req = Request::get("/_federation/gossip/peers").body(Body::empty()).unwrap();
    let page = send(&router(Arc::clone(state)), req).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let answer: Value = serde_json::from_str(&page.body).unwrap();
    let peers = answer["known_peers"].as_array().unwrap();
    peers.iter().map(|p| p["name"].as_str().unwrap().to_string()).collect()
}

async fn override_of(state: &FederationState, client: &str) -> Option<u32> {
    state
        .peer_overrides
        .for_ip(state.backend.as_ref(), &state.cipher, AllowInsecure, client)
        .await
}

async fn ban_in_storage(state: &FederationState, name: &str) {
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let banned = domain::peer::ban(backend, cipher, name, "spam", "admin", AllowInsecure).await;
    assert!(banned.unwrap());
}

#[tokio::test]
async fn a_peer_banned_on_the_page_is_not_vouched_for_any_more() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    link(&state, "acme", "http://127.0.0.7:1", None).await;
    assert_eq!(vouched(&state).await, ["acme"]);

    let req = Request::post("/_peers")
        .header("x-gitquarry-user", "alice")
        .header("x-gitquarry-csrf", "csrf-from-core")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("action=ban_peer&name=acme&reason=spam"))
        .unwrap();
    assert_eq!(send(&router(Arc::clone(&state)), req).await.status, StatusCode::OK);

    assert_eq!(vouched(&state).await, Vec::<String>::new());
}

#[tokio::test]
async fn a_ban_a_sister_pushes_counts_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    make_sister(&state, "sis", "http://127.0.0.1:1").await;
    link(&state, "acme", "http://127.0.0.7:1", Some(1000)).await;
    assert!(vouched(&state).await.contains(&"acme".to_string()));
    assert_eq!(override_of(&state, "127.0.0.7").await, Some(1000));

    let event = json!({ "peer_name": "acme", "git_base_url": "https://acme.example", "action": "ban" });
    let req = Request::post("/_federation/sister/ban-event")
        .header(header::AUTHORIZATION, format!("Bearer {SECRET}"))
        .body(Body::from(event.to_string()))
        .unwrap();
    assert_eq!(send(&router(Arc::clone(&state)), req).await.status, StatusCode::OK);

    assert_eq!(vouched(&state).await, ["sis"]);
    assert_eq!(override_of(&state, "127.0.0.7").await, None);
}

#[tokio::test]
async fn a_ban_learned_from_a_sisters_list_counts_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let bans = json!([{
        "peer_name": "acme", "git_base_url": "", "ban_reason": "spam", "banned_by": "bob", "banned_at": null
    }]);
    let (sister_url, _) = spawn_fake(bans).await;
    make_sister(&state, "sis", &sister_url).await;
    link(&state, "acme", "http://127.0.0.7:1", Some(1000)).await;
    assert!(vouched(&state).await.contains(&"acme".to_string()));
    assert_eq!(override_of(&state, "127.0.0.7").await, Some(1000));

    let shutdown = ModuleShutdown::default();
    let tick = tokio::spawn(sister::run_periodic_reconcile_tick(
        shutdown.clone(),
        Arc::clone(&state),
        3600,
    ));
    // The first one comes at once. A drain drops a call still under way, so it
    // waits for the ban to show: a fixed pause is too short on a loaded machine.
    for _ in 0..600 {
        if vouched(&state).await == ["sis"] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    shutdown.begin_drain();
    tick.await.unwrap();

    assert_eq!(vouched(&state).await, ["sis"]);
    assert_eq!(override_of(&state, "127.0.0.7").await, None);
}

/// Straight in the bucket, as another process on it bans one: the ticks are
/// minutes apart, and nobody may have asked this instance anything meanwhile.
#[tokio::test]
async fn an_instance_banned_since_the_last_tick_is_not_announced_to() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FederationState {
        self_announce: Some(GossipCandidateWire {
            name: "me".to_string(),
            web_base_url: "http://127.0.0.1:1".to_string(),
            git_base_url: "http://127.0.0.1:1".to_string(),
        }),
        ..Arc::unwrap_or_clone(federation_state(dir.path(), "http://127.0.0.1:1"))
    });
    let (url, hits) = spawn_fake(json!({ "known_peers": [] })).await;
    link(&state, "acme", &url, None).await;
    state.gossip.report("acme", &url, &url, None);
    ban_in_storage(&state, "acme").await;

    let shutdown = ModuleShutdown::default();
    let ticks = tokio::spawn(run_periodic_tick(shutdown.clone(), Arc::clone(&state), 3600, 1, 0));
    tokio::time::sleep(Duration::from_millis(500)).await;
    shutdown.begin_drain();
    ticks.await.unwrap();

    assert_eq!(hits.load(Ordering::SeqCst), 0, "announced to a banned instance");
}

/// The other side of what is kept: a ban that another process stored, which
/// nothing here is told of, cuts the peer off on the next request all the same.
#[tokio::test]
async fn a_ban_another_process_stored_cuts_the_peer_off_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    make_sister(&state, "sis", "http://127.0.0.1:1").await;
    vouched(&state).await;
    override_of(&state, "127.0.0.1").await;
    let lookup = |uri: &'static str| {
        let req = Request::get(uri)
            .header(header::AUTHORIZATION, format!("Bearer {SECRET}"))
            .body(Body::empty())
            .unwrap();
        let app = router(Arc::clone(&state));
        async move { send(&app, req).await }
    };
    let bans = "/_federation/sister/bans";
    assert_eq!(lookup(bans).await.status, StatusCode::OK);

    ban_in_storage(&state, "sis").await;

    assert_eq!(lookup(bans).await.status, StatusCode::UNAUTHORIZED);
    let peer = lookup("/_internal-out/peer/sis").await;
    let peer: Value = serde_json::from_str(&peer.body).unwrap();
    assert_eq!(peer["banned"], true, "{peer}");
}

/// Accepts connections and never answers.
async fn spawn_tarpit() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    url
}

/// Whoever bans a peer waits for the sisters to be told, and so does a drain.
#[tokio::test]
async fn sisters_that_do_not_answer_hold_a_ban_up_for_one_timeout_and_not_one_each() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    for name in ["one", "two", "three"] {
        make_sister(&state, name, &spawn_tarpit().await).await;
    }
    link(&state, "acme", "https://acme.example", None).await;

    let began = Instant::now();
    ban_in_storage(&state, "acme").await;

    assert!(began.elapsed() < Duration::from_secs(18), "{:?}", began.elapsed());
}
