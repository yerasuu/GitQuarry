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
use gitquarry_tracker::storage::board::{Board, put_board};
use gitquarry_wire::Uid;
use gitquarry_wire::shutdown::Grace;
use s3db::Cas;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The bound socket tracker expects core's `tracker_api` on; it accepts
/// connections (queued) but answers nothing until [`serve_core_tracker_api`]
/// is called with the finished `AppContext`.
pub struct CoreApiPort(tokio::net::TcpListener);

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
    let core_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binding core's tracker API listener");
    let core_port = core_listener
        .local_addr()
        .expect("reading core's tracker API port")
        .port();
    let state = TrackerState {
        backend: Arc::clone(&base.backend),
        cipher: Arc::clone(&base.cipher),
        core: CoreClient::new(format!("http://127.0.0.1:{core_port}/_internal"), "unused".to_string())
            .expect("building the tracker's core client"),
        background: Default::default(),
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
    (state, link, CoreApiPort(core_listener), calls)
}

/// Waits for what `tracker`'s writes left running after their answer, as the
/// process does when it stops: by draining. It may be called again, since a write
/// made later still runs what it starts.
pub async fn background_done(tracker: &TrackerState) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binding the draining listener");
    tracker.background.begin_drain();
    let drained = tracker
        .background
        .serve(listener, axum::Router::new(), Grace::DEFAULT, "tracker");
    drained.await.expect("draining the tracker");
}

/// Stores a board with no columns for `uid`, for tests that lay out their
/// own. The repo's board must not have been stored yet.
pub async fn blank_board(ctx: &AppContext, uid: &Uid) {
    let board = Board::default();
    let cas = put_board(ctx.backend().as_ref(), &ctx.cipher, uid, &board, None)
        .await
        .expect("storing the empty board");
    assert_eq!(cas, Cas::Ok, "the board was already stored");
}

/// Core's real `tracker_api` over `ctx`, on the socket [`spawn_tracker`]
/// pointed tracker at.
pub async fn serve_core_tracker_api(ctx: Arc<AppContext>, port: CoreApiPort) {
    let CoreApiPort(listener) = port;
    tokio::spawn(async move {
        gitquarry_core::tracker_api::serve(
            listener,
            ctx,
            gitquarry_wire::ipc::AcceptedTokens::new("unused".to_string(), None),
        )
        .await
        .expect("serving core's tracker API");
    });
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
