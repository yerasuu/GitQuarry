//! A drain doesn't wait for a sister: a reconcile pass that is asking one
//! that never answers ends with it, not with that call's timeout, and asks
//! no other.

use gitquarry_federation::access;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::sister;
use gitquarry_test_support::federation_state;
use gitquarry_wire::shutdown::ModuleShutdown;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Accepts connections and never answers, counting them.
async fn spawn_tarpit() -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            held.push(stream);
        }
    });
    (url, calls)
}

#[tokio::test]
async fn a_reconcile_pass_ends_with_the_drain() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let (url, calls) = spawn_tarpit().await;
    for name in ["one", "two"] {
        let peer = Peer {
            name: name.to_string(),
            web_base_url: url.clone(),
            git_base_url: url.clone(),
            ..Default::default()
        };
        access::put_peer(backend, cipher, &peer, None).await.unwrap();
        sister::request(backend, cipher, name).await.unwrap();
        sister::confirm_after_handshake(backend, cipher, name, "secret")
            .await
            .unwrap();
    }

    let shutdown = ModuleShutdown::default();
    let tick = tokio::spawn(sister::run_periodic_reconcile_tick(
        shutdown.clone(),
        Arc::clone(&state.backend),
        Arc::clone(&state.cipher),
        3600,
        state.peer_transport,
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    while calls.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "no sister was called");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    shutdown.begin_drain();
    tokio::time::timeout(Duration::from_secs(4), tick)
        .await
        .expect("the pass outlived the drain")
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
