//! What the auto-link tick's corroboration can cost this instance
//! (FED-P-016): every linked peer hands it up to 64 candidates to dial, so
//! the dials in flight at once and the time the pass takes have to be bounded
//! by this instance, not by how many peers are linked or how slow their
//! candidates are.

#[path = "common/frozen_clock.rs"]
mod frozen_clock;

use axum::http::header;
use axum::routing::get;
use frozen_clock::{freeze, pause_for, soon};
use gitquarry_federation::access;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::gossip::run_auto_link_tick;
use gitquarry_federation::state::FederationState;
use gitquarry_test_support::federation_state;
use gitquarry_wire::shutdown::ModuleShutdown;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Accepts connections on every loopback address and never answers, holding
/// each one open.
fn spawn_tarpit() -> u16 {
    let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            held.push(stream);
        }
    });
    port
}

/// One check being answered. Counted out on drop, not at the end of the
/// handler, which never gets there when the caller hangs up first (its dial
/// ran out of time): counted that way, the check would stay in flight.
struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    fn enter(in_flight: Arc<AtomicUsize>, peak: &AtomicUsize) -> Self {
        let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(now, Ordering::SeqCst);
        Self(in_flight)
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// An instance on every loopback address, going by any name and slow to say
/// so, recording the most checks it ever had in flight at once and how many it
/// got.
async fn spawn_slow_instance() -> (u16, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let total = Arc::new(AtomicUsize::new(0));
    let (seen, count) = (Arc::clone(&peak), Arc::clone(&total));
    let app = axum::Router::new().route(
        "/_federation/gossip/peers",
        get(move || {
            count.fetch_add(1, Ordering::SeqCst);
            let (in_flight, peak) = (Arc::clone(&in_flight), Arc::clone(&seen));
            async move {
                let _check = InFlight::enter(in_flight, &peak);
                pause_for(Duration::from_millis(300)).await;
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"known_peers":[],"confirmed":true}"#,
                )
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (port, peak, total)
}

/// A linked peer listing `count` candidates of its own, each a loopback address
/// of its own at `port`, since one instance is only ever dialed once.
async fn spawn_peer_listing(peer: usize, count: u8, port: u16) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let known: Vec<_> = (1..=count)
        .map(|i| {
            let url = format!("http://127.0.{}.{i}:{port}", peer + 1);
            serde_json::json!({ "name": format!("c{peer}-{i}"), "web_base_url": url, "git_base_url": url })
        })
        .collect();
    let body = serde_json::to_vec(&serde_json::json!({ "known_peers": known })).unwrap();
    let app = axum::Router::new().route(
        "/_federation/gossip/peers",
        get(move || async move { ([(header::CONTENT_TYPE, "application/json")], body) }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn link_peers(state: &FederationState, count: usize, listed: u8, candidates_port: u16) {
    for i in 0..count {
        link_peer(state, i, spawn_peer_listing(i, listed, candidates_port).await).await;
    }
}

async fn link_peer(state: &FederationState, i: usize, url: String) {
    let peer = Peer {
        name: format!("peer{i}"),
        web_base_url: url.clone(),
        git_base_url: url,
        ..Default::default()
    };
    access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

async fn tick(state: &FederationState) {
    // No candidate reaches 100 sources: only the corroboration pass runs.
    run_auto_link_tick(&ModuleShutdown::default(), state, 100, 0).await;
}

/// Sixteen peers, as each has at most 4 dials of its own: eight would stay
/// within the 32 without any limit on the whole tick.
#[tokio::test]
async fn corroboration_dials_a_bounded_number_of_candidates_at_once() {
    let _clock = freeze();
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (instance, peak, _) = spawn_slow_instance().await;
    link_peers(&state, 16, 8, instance).await;

    soon(tick(&state)).await;

    let peak = peak.load(Ordering::SeqCst);
    assert!(peak > 0, "no candidate was checked");
    assert!(peak <= 32, "{peak} candidate dials in flight at once");
    assert!(!state.gossip.snapshot().is_empty());
}

/// Each candidate hangs until the 10 s request timeout: at a bounded number
/// at once, 256 of them would hold one tick for minutes.
#[tokio::test]
async fn corroboration_takes_at_most_its_budget() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    link_peers(&state, 4, 64, spawn_tarpit()).await;

    let began = Instant::now();
    tick(&state).await;

    assert!(began.elapsed() < Duration::from_secs(40), "{:?}", began.elapsed());
    assert!(state.gossip.snapshot().is_empty());
}

#[tokio::test]
async fn a_candidate_several_peers_list_is_checked_once_a_tick() {
    let _clock = freeze();
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (instance, _, total) = spawn_slow_instance().await;
    for i in 0..5 {
        link_peer(&state, i, spawn_peer_listing(0, 64, instance).await).await;
    }

    soon(tick(&state)).await;

    assert_eq!(total.load(Ordering::SeqCst), 64);
    assert_eq!(state.gossip.snapshot().len(), 64);
}
