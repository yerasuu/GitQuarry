//! What the gossip table forgets, and how often an instance that stopped
//! answering is dialed: anyone can make this instance hear of a target, so
//! one that is gone must cost less and less, then nothing.
//!
//! The clock is tokio's: paused only between two calls, since a paused clock
//! would run every request into its timeout.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse;
use gitquarry_federation::gossip::{GossipCandidateWire, GossipTable, run_auto_link_tick, run_periodic_tick};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use gitquarry_wire::shutdown::ModuleShutdown;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

/// Longer than any wait between two dials of a failing target.
const PAST_ANY_WAIT: Duration = Duration::from_secs(61 * 60);
const PAST_EXPIRY: Duration = Duration::from_secs(25 * 60 * 60);

/// An instance going by any name that can be taken down, counting every request it gets.
struct Target {
    url: String,
    up: Arc<AtomicBool>,
    hits: Arc<AtomicUsize>,
}

impl Target {
    async fn spawn(up: bool) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (up, hits) = (Arc::new(AtomicBool::new(up)), Arc::new(AtomicUsize::new(0)));
        let (is_up, seen) = (Arc::clone(&up), Arc::clone(&hits));
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| async move {
            seen.fetch_add(1, Ordering::SeqCst);
            let body = match uri.path() {
                _ if !is_up.load(Ordering::SeqCst) => return StatusCode::BAD_GATEWAY.into_response(),
                "/_api/instance" => r#"{"name":"x","version":"1"}"#,
                "/_federation/gossip/peers" => r#"{"known_peers":[],"confirmed":true}"#,
                "/_federation/gossip/announce" => r#"{"known_peers":[]}"#,
                _ => return StatusCode::NOT_FOUND.into_response(),
            };
            ([(header::CONTENT_TYPE, "application/json")], body).into_response()
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Target { url, up, hits }
    }

    fn take_hits(&self) -> usize {
        self.hits.swap(0, Ordering::SeqCst)
    }
}

fn wire(name: &str, url: &str) -> GossipCandidateWire {
    GossipCandidateWire {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
    }
}

async fn announce(state: &Arc<FederationState>, instance: &GossipCandidateWire, known_peers: &[GossipCandidateWire]) {
    let body = serde_json::json!({ "instance": instance, "known_peers": known_peers });
    let req = Request::post("/_federation/gossip/announce")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    assert_eq!(send(&router(Arc::clone(state)), req).await.status, StatusCode::OK);
}

async fn advance(by: Duration) {
    tokio::time::pause();
    tokio::time::advance(by).await;
    tokio::time::resume();
}

/// Under as many names or paths as a list holds, a target is dialed once.
#[tokio::test]
async fn one_announce_dials_a_target_once() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    for up in [true, false] {
        let target = Target::spawn(up).await;
        let names: Vec<_> = (0..100).map(|i| wire(&format!("n{i}"), &target.url)).collect();
        announce(&state, &names[0], &names).await;
        assert_eq!(target.take_hits(), 1);
    }

    let target = Target::spawn(false).await;
    let paths: Vec<_> = (0..100)
        .map(|i| wire(&format!("n{i}"), &format!("{}/p{i}", target.url)))
        .collect();
    announce(&state, &paths[0], &paths).await;
    assert_eq!(target.take_hits(), 1);
}

#[tokio::test]
async fn a_target_that_failed_is_not_dialed_again_until_its_wait_is_over() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let target = Target::spawn(false).await;
    let candidate = wire("late", &target.url);

    for _ in 0..5 {
        announce(&state, &candidate, &[]).await;
    }
    assert_eq!(target.take_hits(), 1);

    target.up.store(true, Ordering::SeqCst);
    advance(PAST_ANY_WAIT).await;
    announce(&state, &candidate, &[]).await;
    assert_eq!(target.take_hits(), 1);
    assert_eq!(state.gossip.snapshot().len(), 1);
}

/// The table is announced to on every tick, so what died since it got in used
/// to be dialed on every one of them.
#[tokio::test]
async fn an_entry_that_died_is_not_dialed_on_every_tick() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FederationState {
        self_announce: Some(wire("me", "http://127.0.0.1:1")),
        ..Arc::unwrap_or_clone(federation_state(dir.path(), "http://127.0.0.1:1"))
    });
    let target = Target::spawn(true).await;
    announce(&state, &wire("dying", &target.url), &[]).await;
    target.up.store(false, Ordering::SeqCst);
    target.take_hits();

    let shutdown = ModuleShutdown::default();
    let ticks = tokio::spawn(run_periodic_tick(shutdown.clone(), Arc::clone(&state), 1, 3, 0));
    tokio::time::sleep(Duration::from_millis(4500)).await;
    shutdown.begin_drain();
    ticks.await.unwrap();

    // The announce, and the check that it is really down.
    let hits = target.take_hits();
    assert!((1..=2).contains(&hits), "{hits} requests to a dead target");
    assert!(state.gossip.relay().is_empty(), "a dead entry is still passed on");
}

#[tokio::test]
async fn an_entry_that_stays_dead_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let target = Target::spawn(true).await;
    let candidate = wire("gone", &target.url);
    announce(&state, &candidate, &[]).await;
    target.up.store(false, Ordering::SeqCst);

    for _ in 0..5 {
        assert_eq!(state.gossip.snapshot().len(), 1);
        announce(&state, &candidate, &[]).await;
        advance(PAST_ANY_WAIT).await;
    }
    run_auto_link_tick(&ModuleShutdown::default(), &state, 3, 0).await;

    assert!(state.gossip.snapshot().is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_entry_nobody_reports_expires() {
    let table = GossipTable::default();
    let url = "https://acme.example";
    table.report("acme", url, url, Some("linked-a"));
    table.report("kept", "https://kept.example", "https://kept.example", None);

    tokio::time::advance(PAST_EXPIRY / 2).await;
    table.report("kept", "https://kept.example", "https://kept.example", None);
    table.expire();
    assert_eq!(table.snapshot().len(), 2);

    tokio::time::advance(PAST_EXPIRY / 2).await;
    table.expire();
    let left: Vec<_> = table.snapshot().into_iter().map(|c| c.name).collect();
    assert_eq!(left, ["kept"]);
}

/// A linked peer that no longer lists a candidate, having unlinked or banned
/// it, stops vouching for it even while others keep the entry alive.
#[tokio::test(start_paused = true)]
async fn a_vouch_that_is_not_repeated_expires() {
    let table = GossipTable::default();
    let url = "https://acme.example";
    let peers = [gitquarry_federation::entities::Peer {
        name: "linked-a".to_string(),
        web_base_url: "https://linked-a.example".to_string(),
        ..Default::default()
    }];
    table.report("acme", url, url, Some("linked-a"));
    assert_eq!(table.auto_link_candidates(1, 0, &peers).len(), 1);

    tokio::time::advance(PAST_EXPIRY / 2).await;
    table.report("acme", url, url, None);
    tokio::time::advance(PAST_EXPIRY / 2).await;
    table.expire();

    assert_eq!(table.snapshot().len(), 1);
    assert!(table.auto_link_candidates(1, 0, &peers).is_empty());
}
