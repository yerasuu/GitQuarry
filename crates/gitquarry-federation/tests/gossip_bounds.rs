//! What one gossip seed can cost this instance (FED-F-012, FED-F-013,
//! FED-Q-004): it never holds the listener back at startup nor a shutdown
//! once draining, and its answer is verified
//! under the same cap an inbound announce gets, at once rather than one
//! dial after another.

#[path = "common/frozen_clock.rs"]
mod frozen_clock;

use axum::http::header;
use axum::routing::{get, post};
use frozen_clock::{freeze, pause_for, soon};
use gitquarry_federation::gossip::{GossipCandidateWire, GossipTable, bootstrap_seeds};
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_test_support::module_process::ModuleProcess;
use std::io::{ErrorKind, Read};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_gitquarry-federation");

/// Accepts connections on every loopback address and never answers, holding each one open.
struct Tarpit {
    port: u16,
    held: Arc<Mutex<Vec<TcpStream>>>,
}

impl Tarpit {
    fn spawn() -> Self {
        let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let held = Arc::new(Mutex::new(Vec::new()));
        let accepted = Arc::clone(&held);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                stream.set_nonblocking(true).unwrap();
                accepted.lock().unwrap().push(stream);
            }
        });
        Tarpit { port, held }
    }

    fn dialed(&self) -> usize {
        self.held.lock().unwrap().len()
    }

    /// Connections the caller has closed, having stopped waiting for an answer.
    fn given_up(&self) -> usize {
        let is_open = |mut stream: &TcpStream| {
            let mut request = [0; 4096];
            loop {
                match stream.read(&mut request) {
                    Ok(0) => return false,
                    Ok(_) => {}
                    Err(e) => return e.kind() == ErrorKind::WouldBlock,
                }
            }
        };
        self.held.lock().unwrap().iter().filter(|s| !is_open(s)).count()
    }

    fn wait_dialed(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.dialed() == 0 {
            assert!(Instant::now() < deadline, "never dialed");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// An instance on every loopback address, going by any name, counting the dials.
async fn spawn_instance() -> (u16, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&hits);
    let app = axum::Router::new().route(
        "/_federation/gossip/peers",
        get(move || {
            seen.fetch_add(1, Ordering::Relaxed);
            async {
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"known_peers":[],"confirmed":true}"#,
                )
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (port, hits)
}

/// A seed answering every announce with `count` candidates, each a loopback
/// address of its own at `port`, since one instance is only ever dialed once.
async fn spawn_seed(count: u8, port: u16) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let seed_url = format!("http://{}", listener.local_addr().unwrap());
    let known: Vec<_> = (0..count)
        .map(|i| {
            let url = format!("http://127.0.1.{i}:{port}");
            serde_json::json!({ "name": format!("c{i}"), "web_base_url": url, "git_base_url": url })
        })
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
    let _clock = freeze();
    let (instance, hits) = spawn_instance().await;
    let seed = spawn_seed(250, instance).await;
    let table = Arc::new(GossipTable::default());

    soon(bootstrap_seeds(&table, &[seed], &me(), AllowInsecure)).await;

    assert_eq!(hits.load(Ordering::Relaxed), 64);
    assert_eq!(table.snapshot().len(), 64);
}

/// Every candidate hangs until the 10 s request timeout: dialled one after
/// another, 16 of them hold one announce for close to three minutes.
#[tokio::test]
async fn candidates_that_never_answer_cost_one_timeout_not_one_each() {
    let _clock = freeze();
    let tarpit = Tarpit::spawn();
    let seed = spawn_seed(16, tarpit.port).await;
    let table = Arc::new(GossipTable::default());
    let announce = tokio::spawn({
        let table = Arc::clone(&table);
        async move { bootstrap_seeds(&table, &[seed], &me(), AllowInsecure).await }
    });

    soon(async {
        while tarpit.dialed() < 16 {
            pause_for(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(!announce.is_finished(), "didn't wait for the candidates");
    tokio::time::advance(Duration::from_secs(11)).await;

    soon(announce).await.unwrap();
    assert!(table.snapshot().is_empty());
}

/// Told by the order of events, not by a clock: how long a start takes is up
/// to the machine (the key derivation alone is seconds of CPU in a debug
/// build), but a listener that waits for the seed only comes up once the
/// seed has been given up on.
#[test]
fn a_seed_that_never_answers_does_not_hold_the_listener_back() {
    let dir = tempfile::tempdir().unwrap();
    let tarpit = Tarpit::spawn();
    let seed = format!("http://127.0.0.1:{}", tarpit.port);
    let extra = format!(
        "instance_name = \"acme\"\nallow_insecure_peers = true\nown_web_base_url = \"http://127.0.0.1:1\"\n\
         own_git_base_url = \"http://127.0.0.1:1\"\nseed_peers = [\"{seed}\"]\nshutdown_grace_secs = 1"
    );

    let mut module = ModuleProcess::start(
        EXE,
        "GITQUARRY_FEDERATION_CONFIG",
        dir.path(),
        "http://127.0.0.1:1/_internal",
        &extra,
    );
    assert_eq!(tarpit.given_up(), 0, "listened after the seed\n{}", module.log());
    tarpit.wait_dialed();

    module.sigterm();
    module.wait_exit(Duration::from_secs(60));
    ModuleProcess::assert_no_process_left(dir.path());
}

/// A seed still being contacted is the instance's own business, not
/// something a shutdown waits on (FED-Q-004).
#[test]
fn a_drain_does_not_wait_for_a_seed_that_never_answers() {
    let dir = tempfile::tempdir().unwrap();
    let tarpit = Tarpit::spawn();
    let seed = format!("http://127.0.0.1:{}", tarpit.port);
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
    tarpit.wait_dialed();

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
