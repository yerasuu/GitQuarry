//! `readiness::check`, what `/_readyz` answers: each check failing on its
//! own with its reason code, the cache, the bound on a hung bucket, and the
//! modules over real loopback HTTP.

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use gitquarry_core::app::{AppContext, ArtifactsLink, FederationLink, TrackerLink};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::migrations::{CURRENT_DATA_VERSION, DataVersion};
use gitquarry_core::readiness::{self, CACHE_FOR, CHECK_TIMEOUT, Module, Reason, Verdict};
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::{cipher, ctx};
use s3db::Singleton;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Answers like the backend it wraps until `fail` is set, then errors or,
/// with `hang`, never answers at all.
#[derive(Debug)]
struct Switchable {
    inner: Arc<dyn Backend>,
    fail: AtomicBool,
    hang: bool,
}

impl Switchable {
    async fn gate(&self) -> anyhow::Result<()> {
        if !self.fail.load(Ordering::SeqCst) {
            return Ok(());
        }
        if self.hang {
            std::future::pending::<()>().await;
        }
        anyhow::bail!("connection reset by the test")
    }
}

#[async_trait::async_trait]
impl Backend for Switchable {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.gate().await?;
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.gate().await?;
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

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// `ctx` with its ssh:// listener running, as the server has it once
/// started.
async fn serving(ctx: AppContext) -> Arc<AppContext> {
    let ctx = Arc::new(ctx);
    let port = free_port();
    tokio::spawn({
        let ctx = Arc::clone(&ctx);
        async move { gitquarry_core::git::ssh::run_server(&format!("127.0.0.1:{port}"), ctx).await }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err() {
        assert!(Instant::now() < deadline, "the ssh listener never came up");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The flag is set right after the bind the connect just saw.
    tokio::time::sleep(Duration::from_millis(50)).await;
    ctx
}

/// Serves `app` on a loopback port and returns its base URL.
async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{addr}")
}

/// A module whose health route answers `status`.
async fn module_answering(status: StatusCode) -> String {
    serve(Router::new().route("/_internal/health", get(move || async move { status }))).await
}

fn tracker_link(base_url: String) -> TrackerLink {
    TrackerLink {
        base_url,
        internal_token: "token".to_string(),
        http: gitquarry_wire::ipc::loopback_client().unwrap(),
    }
}

fn artifacts_link(base_url: String) -> ArtifactsLink {
    ArtifactsLink {
        base_url,
        internal_token: "token".to_string(),
        http: gitquarry_wire::ipc::streaming_loopback_client().unwrap(),
        max_request_bytes: gitquarry_core::app::ARTIFACTS_MAX_REQUEST_BYTES,
    }
}

#[tokio::test]
async fn a_started_instance_over_a_healthy_bucket_is_ready() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = serving(ctx(dir.path())).await;
    assert_eq!(readiness::check(&ctx).await, Verdict::Ready);
}

#[tokio::test]
async fn without_the_ssh_listener_it_is_not_ready() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    assert_eq!(readiness::check(&ctx).await, Verdict::NotReady(Reason::Ssh));
}

#[tokio::test]
async fn withdrawing_answers_draining_at_once_even_over_a_cached_ready() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = serving(ctx(dir.path())).await;
    assert_eq!(readiness::check(&ctx).await, Verdict::Ready);

    ctx.shutdown.withdraw();
    assert_eq!(readiness::check(&ctx).await, Verdict::NotReady(Reason::Draining));
}

#[tokio::test]
async fn a_bucket_that_fails_shows_once_the_cached_verdict_expires() {
    let dir = tempfile::tempdir().unwrap();
    let base = ctx(dir.path());
    let switchable = Arc::new(Switchable {
        inner: Arc::clone(&base.backend),
        fail: AtomicBool::new(false),
        hang: false,
    });
    let ctx = serving(AppContext {
        backend: Arc::clone(&switchable) as Arc<dyn Backend>,
        ..base
    })
    .await;
    assert_eq!(readiness::check(&ctx).await, Verdict::Ready);

    switchable.fail.store(true, Ordering::SeqCst);
    assert_eq!(
        readiness::check(&ctx).await,
        Verdict::Ready,
        "a probe flood must hit the cache"
    );
    tokio::time::sleep(CACHE_FOR + Duration::from_millis(100)).await;
    assert_eq!(readiness::check(&ctx).await, Verdict::NotReady(Reason::Bucket));

    switchable.fail.store(false, Ordering::SeqCst);
    tokio::time::sleep(CACHE_FOR + Duration::from_millis(100)).await;
    assert_eq!(readiness::check(&ctx).await, Verdict::Ready);
}

#[tokio::test]
async fn a_bucket_that_never_answers_is_not_ready_within_the_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let base = ctx(dir.path());
    let switchable = Arc::new(Switchable {
        inner: Arc::clone(&base.backend),
        fail: AtomicBool::new(false),
        hang: true,
    });
    let ctx = serving(AppContext {
        backend: Arc::clone(&switchable) as Arc<dyn Backend>,
        ..base
    })
    .await;
    switchable.fail.store(true, Ordering::SeqCst);

    let started = Instant::now();
    assert_eq!(readiness::check(&ctx).await, Verdict::NotReady(Reason::Bucket));
    assert!(started.elapsed() < CHECK_TIMEOUT + Duration::from_secs(1));
}

#[tokio::test]
async fn a_key_that_does_not_open_the_bucket_is_not_ready() {
    let dir = tempfile::tempdir().unwrap();
    let base = ctx(dir.path());
    gitquarry_core::storage::settings::put_settings(base.backend.as_ref(), &Default::default(), None, &cipher())
        .await
        .unwrap();
    let other = Cipher::derive("another passphrase", &[7u8; s3db_crypto::SALT_LEN]).unwrap();
    let ctx = serving(AppContext {
        cipher: Arc::new(other),
        ..base
    })
    .await;
    assert_eq!(readiness::check(&ctx).await, Verdict::NotReady(Reason::Cipher));
}

#[tokio::test]
async fn a_reader_floor_above_this_binary_is_not_ready() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = serving(ctx(dir.path())).await;
    let floor = Singleton::new(".conf/data-version.json");
    let (mut state, etag) = floor.get::<DataVersion>(ctx.backend.as_ref(), &cipher()).await.unwrap();
    state.min_reader = CURRENT_DATA_VERSION + 1;
    floor
        .put(ctx.backend.as_ref(), &cipher(), &state, etag.as_deref())
        .await
        .unwrap();
    assert_eq!(readiness::check(&ctx).await, Verdict::NotReady(Reason::DataVersion));
}

#[tokio::test]
async fn a_configured_module_that_is_down_is_not_ready() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = serving(AppContext {
        tracker: Some(tracker_link(format!("http://127.0.0.1:{}", free_port()))),
        ..ctx(dir.path())
    })
    .await;
    assert_eq!(
        readiness::check(&ctx).await,
        Verdict::NotReady(Reason::Module(Module::Tracker))
    );
}

#[tokio::test]
async fn a_module_at_another_wire_version_is_not_ready() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = serving(AppContext {
        artifacts: Some(artifacts_link(module_answering(StatusCode::CONFLICT).await)),
        ..ctx(dir.path())
    })
    .await;
    assert_eq!(
        readiness::check(&ctx).await,
        Verdict::NotReady(Reason::Module(Module::Artifacts))
    );
}

#[tokio::test]
async fn every_configured_module_answering_is_ready() {
    let dir = tempfile::tempdir().unwrap();
    let federation_dir = tempfile::tempdir().unwrap();
    let base = ctx(dir.path());
    let (_tracker, tracker, _core_port) = gitquarry_test_support::spawn_tracker(&base).await;
    let federation = serve(gitquarry_federation::web::router(
        gitquarry_test_support::federation_state(federation_dir.path(), "http://127.0.0.1:1"),
    ))
    .await;
    let ctx = serving(AppContext {
        tracker: Some(tracker),
        artifacts: Some(artifacts_link(module_answering(StatusCode::OK).await)),
        federation: Some(FederationLink {
            base_url: federation,
            internal_token: "token".to_string(),
            http: gitquarry_wire::ipc::loopback_client().unwrap(),
            peer_transport: gitquarry_core::peer_guard::PeerTransport::SecureOnly,
        }),
        ..base
    })
    .await;
    assert_eq!(readiness::check(&ctx).await, Verdict::Ready);
}

#[test]
fn reason_codes_are_short_and_stable() {
    let codes = [
        (Reason::Draining, "draining"),
        (Reason::Ssh, "ssh"),
        (Reason::Bucket, "bucket"),
        (Reason::Cipher, "cipher"),
        (Reason::DataVersion, "data_version"),
        (Reason::Module(Module::Tracker), "module:tracker"),
        (Reason::Module(Module::Artifacts), "module:artifacts"),
        (Reason::Module(Module::Federation), "module:federation"),
    ];
    for (reason, code) in codes {
        assert_eq!(reason.to_string(), code);
    }
}
