//! A real `gitquarry-tracker` (its own `web::router`) on `127.0.0.1:0`, over
//! the *same* backend and cipher as the test's `AppContext` — one bucket,
//! one passphrase, exactly how core and tracker share a bucket in a real
//! deploy (`docs/tracker-binary-split-concept.md`). Not a hand-rolled fake,
//! so the tests exercise the real loopback contract.
//!
//! Tracker's own client back into core reaches core's real `tracker_api`
//! ([`serve_core_tracker_api`]), so the workflow states tracker derives
//! open/closed from are the repo's own.

use crate::Work;
use gitquarry_core::app::{AppContext, ResolvedRepo, TrackerLink};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_tracker::core_client::CoreClient;
use gitquarry_tracker::state::{TrackerState, TrackerTarget};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Where tracker expects core's `tracker_api`; nothing listens there until
/// [`serve_core_tracker_api`] is called with the finished `AppContext`.
pub struct CoreApiPort(u16);

/// Tracker's own state (to seed data straight through
/// `gitquarry_tracker::domain::*`) and the link `AppContext::tracker` points
/// at, both over `base`'s backend and cipher. Every issue read or write
/// calls back into core, so it fails until the returned port is served.
pub async fn spawn_tracker(base: &AppContext) -> (TrackerState, TrackerLink, CoreApiPort) {
    let (state, link, port, _calls) = spawn_counted_tracker(base).await;
    (state, link, port)
}

/// [`spawn_tracker`], plus a count of every request the tracker has
/// answered, for tests that bound how many calls a page makes.
pub async fn spawn_counted_tracker(base: &AppContext) -> (TrackerState, TrackerLink, CoreApiPort, Arc<AtomicUsize>) {
    // `tracker_api::run_server` only takes an address, so a free port is
    // found by binding and releasing it first.
    let core_port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("reserving a port for core's tracker API")
        .port();
    let state = TrackerState {
        backend: Arc::clone(&base.backend),
        cipher: Arc::clone(&base.cipher),
        core: CoreClient::new(format!("http://127.0.0.1:{core_port}/_internal"), "unused".to_string())
            .expect("building the tracker's core client"),
    };
    // `router()` rather than `run_server`, which only adds the
    // internal-token check: webui's client sends the header either way.
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let app = gitquarry_tracker::web::router(Arc::new(state.clone())).layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            counter.fetch_add(1, Ordering::SeqCst);
            next.run(req)
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binding the tracker listener");
    let addr = listener.local_addr().expect("reading the tracker listener address");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serving the tracker");
    });
    let link = TrackerLink {
        base_url: format!("http://{addr}"),
        internal_token: "unused".to_string(),
        http: reqwest::Client::new(),
    };
    (state, link, CoreApiPort(core_port), calls)
}

/// Core's real `tracker_api` over `ctx`, on the port [`spawn_tracker`]
/// pointed tracker at; returns once it accepts connections.
pub async fn serve_core_tracker_api(ctx: Arc<AppContext>, port: CoreApiPort) {
    let CoreApiPort(port) = port;
    tokio::spawn(async move {
        gitquarry_core::tracker_api::run_server(
            &format!("127.0.0.1:{port}"),
            ctx,
            gitquarry_wire::ipc::AcceptedTokens::new("unused".to_string(), None),
        )
        .await
        .expect("serving core's tracker API");
    });
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("core's tracker API never started listening on {port}");
}

/// A public `team/proj` whose first commit holds `files`, on an instance
/// with [`spawn_tracker`]'s tracker configured.
pub struct TrackerFixture {
    _dir: tempfile::TempDir,
    pub work: Work,
    pub ctx: Arc<AppContext>,
    pub repo: ResolvedRepo,
    pub tracker: TrackerState,
    pub target: TrackerTarget,
    /// Requests the tracker has answered so far, from webui or anyone else.
    pub tracker_calls: Arc<AtomicUsize>,
}

pub async fn tracker_fixture(files: &[(&str, &str)]) -> TrackerFixture {
    let dir = tempfile::tempdir().expect("creating the fixture dir");
    let base = crate::ctx(dir.path());
    let (tracker, link, core_port, tracker_calls) = spawn_counted_tracker(&base).await;
    let ctx = Arc::new(AppContext {
        tracker: Some(link),
        ..base
    });
    serve_core_tracker_api(Arc::clone(&ctx), core_port).await;
    let repo = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .expect("creating team/proj")
        .expect("team/proj already exists");
    let work = Work::new().await;
    work.commit(files, "initial").await;
    work.push(&repo, "refs/heads/main").await;
    let target = TrackerTarget { uid: repo.uid.clone() };
    TrackerFixture {
        _dir: dir,
        work,
        ctx,
        repo,
        tracker,
        target,
        tracker_calls,
    }
}
