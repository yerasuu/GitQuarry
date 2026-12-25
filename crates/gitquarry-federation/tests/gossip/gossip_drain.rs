//! A drain that catches a gossip tick halfway: what only fills the in-memory
//! table is dropped at once, and a peer being written to storage still is.

use axum::http::header;
use axum::response::IntoResponse;
use gitquarry_federation::access;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::gossip::{GossipCandidateWire, run_auto_link_tick, run_periodic_tick};
use gitquarry_federation::state::FederationState;
use gitquarry_test_support::federation_state;
use gitquarry_test_support::module_process::ModuleProcess;
use gitquarry_wire::shutdown::ModuleShutdown;
use s3db::{Backend, Cas};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_gitquarry-federation");

/// An instance that answers a check of it (its name, `/_api/instance`) its
/// first `checks` times and
/// serves `known_peers` to an announce its first `announces` times, then
/// holds every such request open. Its list is always served.
async fn spawn_instance(
    checks: usize,
    announces: usize,
    known_peers: impl FnOnce(&str) -> serde_json::Value,
) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let list = serde_json::json!({ "known_peers": known_peers(&url), "vouched": true }).to_string();
    let (checked, announced) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let held = Arc::new(AtomicUsize::new(0));
    let counts = Arc::new((checked, announced, Arc::clone(&held)));
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| async move {
        let (checked, announced, held) = &*counts;
        let (body, answers) = match uri.path() {
            path if path == "/_api/instance" || uri.query().is_some() => (
                r#"{"name":"x","version":"1","known_peers":[],"confirmed":true}"#.to_string(),
                checked.fetch_add(1, Ordering::SeqCst) < checks,
            ),
            "/_federation/gossip/announce" => (list, announced.fetch_add(1, Ordering::SeqCst) < announces),
            _ => (list, true),
        };
        if !answers {
            held.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<()>().await;
        }
        ([(header::CONTENT_TYPE, "application/json")], body).into_response()
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, held)
}

fn wire(name: &str, url: &str) -> GossipCandidateWire {
    GossipCandidateWire {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
    }
}

fn state(dir: &std::path::Path) -> FederationState {
    FederationState {
        self_announce: Some(wire("me", "http://127.0.0.1:1")),
        ..Arc::unwrap_or_clone(federation_state(dir, "http://127.0.0.1:1"))
    }
}

/// Links a source that vouches for an instance at `candidate`.
async fn link_source(state: &FederationState, candidate: &str) {
    let (url, _) = spawn_instance(usize::MAX, usize::MAX, |_| {
        serde_json::json!([wire("candidate", candidate)])
    })
    .await;
    let peer = Peer {
        name: "source".to_string(),
        web_base_url: url.clone(),
        git_base_url: url,
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

async fn is_linked(state: &FederationState) -> bool {
    access::get_peer(state.backend.as_ref(), &state.cipher, "candidate")
        .await
        .unwrap()
        .is_some()
}

/// Runs `tick` until `held` has a request open, starts the drain and checks
/// that `tick` ends long before that request would time out.
async fn assert_drain_drops(shutdown: &ModuleShutdown, held: &AtomicUsize, tick: impl Future<Output = ()>) {
    let drain = async {
        while held.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        shutdown.begin_drain();
        Instant::now()
    };
    let (began, ()) = tokio::join!(drain, tick);
    assert!(began.elapsed() < Duration::from_secs(3), "{:?}", began.elapsed());
}

#[tokio::test]
async fn a_drain_drops_the_announces_in_flight() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(state(dir.path()));
    let (url, held) = spawn_instance(usize::MAX, 0, |_| serde_json::json!([])).await;
    state.gossip.report("slow", &url, &url, None);

    let shutdown = ModuleShutdown::default();
    let ticks = run_periodic_tick(shutdown.clone(), Arc::clone(&state), 300, 1, 0);
    assert_drain_drops(&shutdown, &held, ticks).await;
}

#[tokio::test]
async fn a_drain_drops_the_corroboration_in_flight() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let (candidate, held) = spawn_instance(0, 0, |_| serde_json::json!([])).await;
    link_source(&state, &candidate).await;

    let shutdown = ModuleShutdown::default();
    assert_drain_drops(&shutdown, &held, run_auto_link_tick(&shutdown, &state, 1, 0)).await;
}

/// The last check before a peer is linked is a dial like any other.
#[tokio::test]
async fn a_drain_drops_an_auto_link_not_yet_being_written() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let (candidate, held) = spawn_instance(1, 0, |_| serde_json::json!([])).await;
    link_source(&state, &candidate).await;

    let shutdown = ModuleShutdown::default();
    assert_drain_drops(&shutdown, &held, run_auto_link_tick(&shutdown, &state, 1, 0)).await;
    assert!(!is_linked(&state).await);
}

/// Starts the drain as a write reaches the bucket, and takes its time over it.
#[derive(Debug)]
struct DrainingBackend {
    inner: Arc<dyn Backend>,
    shutdown: ModuleShutdown,
}

#[async_trait::async_trait]
impl Backend for DrainingBackend {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.shutdown.begin_drain();
        tokio::time::sleep(Duration::from_millis(500)).await;
        self.inner.put_cas(key, body, expected_etag).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }
    async fn put_stream(&self, key: &str, source: &std::path::Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &std::path::Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn a_drain_waits_for_the_auto_link_being_written() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(dir.path());
    let (candidate, _) = spawn_instance(usize::MAX, 0, |_| serde_json::json!([])).await;
    link_source(&state, &candidate).await;
    let shutdown = ModuleShutdown::default();
    let draining = Arc::new(FederationState {
        backend: Arc::new(DrainingBackend {
            inner: Arc::clone(&state.backend),
            shutdown: shutdown.clone(),
        }),
        ..state.clone()
    });

    run_periodic_tick(shutdown.clone(), draining, 300, 1, 0).await;

    assert!(shutdown.is_draining());
    assert!(is_linked(&state).await);
}

/// The seed answers the bootstrap and gets into the table, then hangs on the
/// first tick's announce.
#[tokio::test(flavor = "multi_thread")]
async fn the_process_exits_at_once_in_the_middle_of_a_tick() {
    let dir = tempfile::tempdir().unwrap();
    let (seed, held) = spawn_instance(1, 1, |url| serde_json::json!([wire("seed", url)])).await;
    let extra = format!(
        "instance_name = \"drained\"\nallow_insecure_peers = true\nown_web_base_url = \"http://127.0.0.1:1\"\n\
         own_git_base_url = \"http://127.0.0.1:1\"\nseed_peers = [\"{seed}\"]\nshutdown_grace_secs = 60"
    );
    let mut module = ModuleProcess::start(
        EXE,
        "GITQUARRY_FEDERATION_CONFIG",
        dir.path(),
        "http://127.0.0.1:1/_internal",
        &extra,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while held.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "no tick announced\n{}", module.log());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let began = Instant::now();
    module.sigterm();
    let status = module.wait_exit(Duration::from_secs(50));

    assert!(status.success(), "{}", module.log());
    assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
    assert!(
        module.log().contains("drain finished, nothing was cut"),
        "{}",
        module.log()
    );
    ModuleProcess::assert_no_process_left(dir.path());
}
