//! The periodic sync against a peer that takes the request and never answers:
//! it must neither hold a drain nor end all later syncs.

use gitquarry_core::app::AppContext;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_mirror_external::engine::run_periodic_sync;
use gitquarry_mirror_external::{access, domain};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;

/// A repo with one enabled mirror at `remote_url`.
async fn mirrored_repo(ctx: &AppContext, remote_url: String) -> Uid {
    let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
        .await
        .unwrap();
    settings.mirror_extra_hosts.push("http://127.0.0.1".to_string());
    let _ = gitquarry_core::storage::settings::put_settings(
        ctx.backend().as_ref(),
        &settings,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    let repo = gitquarry_test_support::repo(ctx, "alice/source").await;
    domain::create(
        ctx,
        &repo.uid,
        access::ExternalMirror {
            remote_url,
            token: gitquarry_mirror_external::publish::MirrorToken::new("t".to_string()),
            enabled: true,
            direction: access::SyncDirection::PushOnly,
            label: "target".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    repo.uid
}

#[tokio::test]
async fn a_drain_cuts_a_sync_whose_forge_never_answers() {
    let root = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(root.path()));
    let forge = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = forge.local_addr().unwrap().port();
    mirrored_repo(&ctx, format!("http://127.0.0.1:{port}/acme/target.git")).await;

    ctx.shutdown.spawn_periodic(run_periodic_sync(Arc::clone(&ctx)));
    let (mut held, _) = tokio::time::timeout(Duration::from_secs(60), forge.accept())
        .await
        .expect("the sync never reached the forge")
        .unwrap();
    assert!(
        held.read(&mut [0; 1024]).await.unwrap() > 0,
        "git closed without a request"
    );
    assert!(
        ctx.shutdown.running_tasks().contains("engine::run_periodic_sync"),
        "{}",
        ctx.shutdown.running_tasks()
    );

    ctx.shutdown.begin_drain();
    // From here only timers can move things on: the wrap-up passes at once.
    tokio::time::pause();
    tokio::time::timeout(Duration::from_secs(60), ctx.shutdown.wait_idle())
        .await
        .expect("the sync outlived its wrap-up");
    assert_eq!(ctx.shutdown.running_tasks(), "");
}

/// Publishing included, which only the periodic sync does.
#[tokio::test]
async fn the_periodic_sync_does_not_touch_a_repo_of_a_backups_replica() {
    let root = tempfile::tempdir().unwrap();
    let mut ctx = gitquarry_test_support::ctx(root.path());
    let uid = mirrored_repo(&ctx, "http://127.0.0.1:9/acme/target.git".to_string()).await;
    let mark = ctx.backend.put_cas(replica_mark::KEY, b"mark".to_vec(), None);
    assert_eq!(mark.await.unwrap(), Cas::Ok);
    let (asked, mut asks) = mpsc::unbounded_channel();
    ctx.backend = Arc::new(Silent {
        inner: Arc::clone(&ctx.backend),
        silent: format!("repos/{uid}/.conf/config.json"),
        asked,
    });
    let ctx = Arc::new(ctx);

    tokio::time::pause();
    ctx.shutdown.spawn_periodic(run_periodic_sync(Arc::clone(&ctx)));
    // Several ticks of the sync.
    let asked = tokio::time::timeout(Duration::from_secs(60 * 60), asks.recv()).await;

    assert!(asked.is_err(), "a replica's repo was synced");
}

/// Never answers a read of `silent`, and reports each one.
#[derive(Debug)]
struct Silent {
    inner: Arc<dyn Backend>,
    silent: String,
    asked: mpsc::UnboundedSender<()>,
}

#[async_trait::async_trait]
impl Backend for Silent {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        if key == self.silent {
            let _ = self.asked.send(());
            std::future::pending::<()>().await;
        }
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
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
    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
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
async fn a_sync_that_never_ends_does_not_end_the_later_ones() {
    let root = tempfile::tempdir().unwrap();
    let mut ctx = gitquarry_test_support::ctx(root.path());
    let uid = mirrored_repo(&ctx, "http://127.0.0.1:9/acme/target.git".to_string()).await;
    let (asked, mut asks) = mpsc::unbounded_channel();
    ctx.backend = Arc::new(Silent {
        inner: Arc::clone(&ctx.backend),
        silent: format!("repos/{uid}/.conf/config.json"),
        asked,
    });
    let ctx = Arc::new(ctx);

    tokio::time::pause();
    ctx.shutdown.spawn_periodic(run_periodic_sync(Arc::clone(&ctx)));
    for tick in 1..=2 {
        tokio::time::timeout(Duration::from_secs(10 * 60 * 60), asks.recv())
            .await
            .unwrap_or_else(|_| panic!("tick {tick} never reached the repo"))
            .unwrap();
    }
}
