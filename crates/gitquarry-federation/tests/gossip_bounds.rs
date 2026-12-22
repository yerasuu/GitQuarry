//! What one gossip seed can cost this instance (FED-F-012, FED-F-013,
//! FED-Q-004): it never holds the listener back at startup nor a shutdown
//! once draining, and its answer is verified
//! under the same cap an inbound announce gets, at once rather than one
//! dial after another.

use axum::http::header;
use axum::routing::{get, post};
use gitquarry_federation::gossip::{GossipCandidateWire, GossipTable, bootstrap_seeds};
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_test_support::module_process::ModuleProcess;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_gitquarry-federation");

/// Accepts connections and never answers, holding each one open.
fn spawn_tarpit() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            held.push(stream);
        }
    });
    url
}

/// A real instance as far as `verify_instance` can tell, counting the dials.
async fn spawn_instance() -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&hits);
    let app = axum::Router::new().route(
        "/_api/instance",
        get(move || {
            seen.fetch_add(1, Ordering::Relaxed);
            async {
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"name":"x","version":"1"}"#,
                )
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, hits)
}

/// A seed answering every announce with `count` candidates, all at `url`.
async fn spawn_seed(count: usize, url: String) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let seed_url = format!("http://{}", listener.local_addr().unwrap());
    let known: Vec<_> = (0..count)
        .map(|i| serde_json::json!({ "name": format!("c{i}"), "web_base_url": url, "git_base_url": url }))
        .collect();
    let body = serde_json::to_vec(&serde_json::json!({ "known_peers": known })).unwrap();
    let app = axum::Router::new().route(
        "/_federation/gossip/announce",
        post(move || async move { ([(header::CONTENT_TYPE, "application/json")], body) }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    seed_url
}

fn me() -> GossipCandidateWire {
    GossipCandidateWire {
        name: "me".to_string(),
        web_base_url: "http://127.0.0.1:1".to_string(),
        git_base_url: "http://127.0.0.1:1".to_string(),
    }
}

#[tokio::test]
async fn a_seed_answer_is_verified_only_up_to_the_relay_cap() {
    let (instance, hits) = spawn_instance().await;
    let seed = spawn_seed(500, instance).await;
    let table = Arc::new(GossipTable::default());

    bootstrap_seeds(&table, &[seed], &me(), AllowInsecure).await;

    assert!(
        hits.load(Ordering::Relaxed) <= 64,
        "{} dials",
        hits.load(Ordering::Relaxed)
    );
    assert!(table.snapshot().len() <= 64, "{} candidates", table.snapshot().len());
    assert!(!table.snapshot().is_empty());
}

/// Every candidate hangs until the 10 s request timeout: dialled one after
/// another, 16 of them hold one announce for close to three minutes.
#[tokio::test]
async fn candidates_that_never_answer_cost_one_timeout_not_one_each() {
    let seed = spawn_seed(16, spawn_tarpit()).await;
    let table = Arc::new(GossipTable::default());

    let began = Instant::now();
    bootstrap_seeds(&table, &[seed], &me(), AllowInsecure).await;

    assert!(began.elapsed() < Duration::from_secs(25), "{:?}", began.elapsed());
    assert!(table.snapshot().is_empty());
}

#[test]
fn a_seed_that_never_answers_does_not_hold_the_listener_back() {
    let dir = tempfile::tempdir().unwrap();
    let seed = spawn_tarpit();
    let extra = format!(
        "instance_name = \"acme\"\nallow_insecure_peers = true\nown_web_base_url = \"http://127.0.0.1:1\"\n\
         own_git_base_url = \"http://127.0.0.1:1\"\nseed_peers = [\"{seed}\"]\nshutdown_grace_secs = 1"
    );

    let began = Instant::now();
    let mut module = ModuleProcess::start(
        EXE,
        "GITQUARRY_FEDERATION_CONFIG",
        dir.path(),
        "http://127.0.0.1:1/_internal",
        &extra,
    );
    let took = began.elapsed();

    module.sigterm();
    module.wait_exit(Duration::from_secs(10));
    assert!(
        took < Duration::from_secs(5),
        "listened after {took:?}\n{}",
        module.log()
    );
    ModuleProcess::assert_no_process_left(dir.path());
}

/// A seed still being contacted is the instance's own business, not
/// something a shutdown waits on (FED-Q-004).
#[test]
fn a_drain_does_not_wait_for_a_seed_that_never_answers() {
    let dir = tempfile::tempdir().unwrap();
    let seed = spawn_tarpit();
    let extra = format!(
        "instance_name = \"acme\"\nallow_insecure_peers = true\nown_web_base_url = \"http://127.0.0.1:1\"\n\
         own_git_base_url = \"http://127.0.0.1:1\"\nseed_peers = [\"{seed}\"]\nshutdown_grace_secs = 30"
    );
    let mut module = ModuleProcess::start(
        EXE,
        "GITQUARRY_FEDERATION_CONFIG",
        dir.path(),
        "http://127.0.0.1:1/_internal",
        &extra,
    );
    std::thread::sleep(Duration::from_millis(500));

    let began = Instant::now();
    module.sigterm();
    let status = module.wait_exit(Duration::from_secs(20));
    let took = began.elapsed();

    assert!(status.success(), "{}", module.log());
    assert!(took < Duration::from_secs(5), "exited after {took:?}\n{}", module.log());
    assert!(
        module.log().contains("drain finished, nothing was cut"),
        "{}",
        module.log()
    );
    ModuleProcess::assert_no_process_left(dir.path());
}
