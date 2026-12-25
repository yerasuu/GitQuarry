//! A seed that is down when this instance starts is asked again, a bounded
//! number of times, and a shutdown never waits for the next attempt.

use axum::http::StatusCode;
use axum::response::IntoResponse;
use gitquarry_federation::gossip::{GossipCandidateWire, retry_seeds};
use gitquarry_federation::state::FederationState;
use gitquarry_test_support::federation_state;
use gitquarry_test_support::module_process::ModuleProcess;
use gitquarry_wire::shutdown::ModuleShutdown;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// A seed that answers 503 to its first `failures` announces and takes the
/// rest, with how many it got.
async fn spawn_seed(failures: usize) -> (String, Arc<AtomicUsize>) {
    let announces = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&announces);
    let app = axum::Router::new().route(
        "/_federation/gossip/announce",
        axum::routing::post(move || {
            let down = counter.fetch_add(1, Ordering::SeqCst) < failures;
            async move {
                if down {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                } else {
                    axum::Json(serde_json::json!({ "known_peers": [] })).into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, announces)
}

fn announcing(root: &std::path::Path) -> Arc<FederationState> {
    Arc::new(FederationState {
        self_announce: Some(GossipCandidateWire {
            name: "me".to_string(),
            web_base_url: "http://127.0.0.1:1".to_string(),
            git_base_url: "http://127.0.0.1:1".to_string(),
        }),
        ..Arc::unwrap_or_clone(federation_state(root, "http://127.0.0.1:1"))
    })
}

#[tokio::test]
async fn only_a_seed_that_still_fails_is_asked_again_and_not_forever() {
    let dir = tempfile::tempdir().unwrap();
    let (recovers, recovers_got) = spawn_seed(2).await;
    let (gone, gone_got) = spawn_seed(usize::MAX).await;

    let retries = retry_seeds(
        ModuleShutdown::default(),
        announcing(dir.path()),
        vec![recovers, gone],
        Duration::from_millis(1),
    );
    tokio::time::timeout(Duration::from_secs(20), retries).await.unwrap();

    assert_eq!(recovers_got.load(Ordering::SeqCst), 3);
    assert_eq!(gone_got.load(Ordering::SeqCst), 10);
}

#[tokio::test]
async fn a_drain_ends_the_wait_for_the_next_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let (seed, got) = spawn_seed(usize::MAX).await;
    let shutdown = ModuleShutdown::default();
    let retries = tokio::spawn(retry_seeds(
        shutdown.clone(),
        announcing(dir.path()),
        vec![seed],
        Duration::from_secs(3600),
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!retries.is_finished());

    shutdown.begin_drain();
    tokio::time::timeout(Duration::from_secs(5), retries)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.load(Ordering::SeqCst), 0);
}

fn start(dir: &std::path::Path, seed: &str) -> ModuleProcess {
    let extra = format!(
        "instance_name = \"acme\"\nallow_insecure_peers = true\nown_web_base_url = \"http://127.0.0.1:1\"\n\
         own_git_base_url = \"http://127.0.0.1:1\"\nseed_peers = [\"{seed}\"]\nshutdown_grace_secs = 30"
    );
    ModuleProcess::start(
        env!("CARGO_BIN_EXE_gitquarry-federation"),
        "GITQUARRY_FEDERATION_CONFIG",
        dir,
        "http://127.0.0.1:1/_internal",
        &extra,
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seed_down_at_startup_is_contacted_once_it_is_back() {
    let dir = tempfile::tempdir().unwrap();
    let (seed, got) = spawn_seed(1).await;
    let mut module = start(dir.path(), &seed);

    let deadline = Instant::now() + Duration::from_secs(30);
    while got.load(Ordering::SeqCst) < 2 {
        assert!(Instant::now() < deadline, "never asked again\n{}", module.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    module.sigterm();
    assert!(module.wait_exit(Duration::from_secs(10)).success(), "{}", module.log());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shutdown_does_not_wait_for_a_pending_retry() {
    let dir = tempfile::tempdir().unwrap();
    let (seed, got) = spawn_seed(usize::MAX).await;
    let mut module = start(dir.path(), &seed);
    let deadline = Instant::now() + Duration::from_secs(10);
    while got.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "never announced\n{}", module.log());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let began = Instant::now();
    module.sigterm();
    assert!(module.wait_exit(Duration::from_secs(20)).success(), "{}", module.log());
    assert!(began.elapsed() < Duration::from_secs(5), "{}", module.log());
    assert!(
        module.log().contains("drain finished, nothing was cut"),
        "{}",
        module.log()
    );
}
