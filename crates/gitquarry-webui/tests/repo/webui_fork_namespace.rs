//! `POST /_fork/<repo>`, driven through `webui::router`: how a bad
//! destination namespace is told apart from a storage failure while
//! resolving it, and what a fork refused for the copy limit answers.

use axum::http::StatusCode;
use gitquarry_core::app::AppContext;
use gitquarry_core::copy_slots::TooManyCopies;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::Session;
use s3db::{DeleteOutcome, ListPage};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The real backend, except that reading a group object fails once armed:
/// the one read `resolve_dest_owner` makes that a request's login and
/// source-repo checks don't.
#[derive(Debug)]
struct FlakyGroups {
    inner: Arc<dyn Backend>,
    armed: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl Backend for FlakyGroups {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        if self.armed.load(Ordering::SeqCst) && key.starts_with(".conf/groups/") {
            anyhow::bail!("injected storage failure reading {key}");
        }
        self.inner.get(key).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.inner.put_cas(key, body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> anyhow::Result<DeleteOutcome> {
        self.inner.delete(key).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<DeleteOutcome> {
        self.inner.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }

    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> anyhow::Result<ListPage> {
        self.inner.list_page(prefix, after, limit).await
    }

    async fn put_stream(&self, key: &str, source: &std::path::Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &std::path::Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct Instance {
    _dir: tempfile::TempDir,
    armed: Arc<AtomicBool>,
    app: axum::Router,
    ctx: Arc<AppContext>,
}

impl Instance {
    /// An instance with a user `alice` owning the public repo `alice/web`.
    async fn new() -> Self {
        Self::with_max_repos(0).await
    }

    /// [`Self::new`] with `limit` as its `max_repos_per_account`.
    async fn with_max_repos(limit: u32) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let armed = Arc::new(AtomicBool::new(false));
        let base = AppContext {
            max_repos_per_account: std::num::NonZeroU32::new(limit),
            ..gitquarry_test_support::ctx(dir.path())
        };
        let ctx = Arc::new(AppContext {
            backend: Arc::new(FlakyGroups {
                inner: Arc::clone(&base.backend),
                armed: Arc::clone(&armed),
            }),
            ..base
        });
        gitquarry_test_support::user(&ctx, "alice", false).await;
        gitquarry_core::domain::repo::create(&ctx, "alice/web", None, None, None, Visibility::Public)
            .await
            .unwrap()
            .unwrap();
        let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
        Self {
            _dir: dir,
            armed,
            app,
            ctx,
        }
    }

    async fn fork_into(&self, namespace: &str, group_reads_fail: bool) -> gitquarry_test_support::Page {
        let alice = Session::login(&self.app, "alice").await;
        self.armed.store(group_reads_fail, Ordering::SeqCst);
        alice
            .post(
                &self.app,
                "/_fork/alice/web",
                &[("namespace", namespace), ("name", "web2")],
            )
            .await
    }
}

#[tokio::test]
async fn unknown_namespace_is_a_form_error() {
    let gq = Instance::new().await;
    let page = gq.fork_into("nowhere", false).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("nowhere"), "{}", page.body);
}

#[tokio::test]
async fn storage_failure_resolving_the_namespace_is_a_server_error() {
    let gq = Instance::new().await;
    let page = gq.fork_into("nowhere", true).await;
    assert_eq!(page.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", page.body);
}

fn refused_for_the_limit(page: &str, account: &str) -> bool {
    [gitquarry_i18n::Locale::Es, gitquarry_i18n::Locale::En]
        .into_iter()
        .any(|locale| page.contains(&gitquarry_i18n::shared::repo::too_many_repos(locale, account, 1)))
}

#[tokio::test]
async fn a_fork_or_a_new_repo_past_the_limit_is_a_form_error() {
    let gq = Instance::with_max_repos(1).await;
    let alice = Session::login(&gq.app, "alice").await;
    for path in ["/_fork/alice/web", "/_new"] {
        let fields = [("namespace", "alice"), ("name", "web2")];
        let page = alice.post(&gq.app, path, &fields).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        assert!(refused_for_the_limit(&page.body, "alice"), "{path}: {}", page.body);
    }
    assert!(gq.ctx.resolve_repo("alice/web2").await.unwrap().is_none());
}

/// The form comes back with what was typed, so the fork can be sent again.
#[tokio::test]
async fn a_fork_over_the_copy_limit_is_a_form_error() {
    let gq = Instance::new().await;
    let alice = Session::login(&gq.app, "alice").await;
    let _slots = (
        gq.ctx.copy_slots.take("alice").await.unwrap(),
        gq.ctx.copy_slots.take("alice").await.unwrap(),
    );
    let fields = [("namespace", "alice"), ("name", "web2")];

    tokio::time::pause();
    let page = alice.post(&gq.app, "/_fork/alice/web", &fields).await;
    tokio::time::resume();

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let told = [gitquarry_i18n::Locale::En, gitquarry_i18n::Locale::Es]
        .iter()
        .any(|locale| {
            page.body
                .contains(&maud::html! { (TooManyCopies.message(*locale)) }.into_string())
        });
    assert!(told && page.body.contains("web2"), "{}", page.body);
    assert!(gq.ctx.resolve_repo("alice/web2").await.unwrap().is_none());
}

#[tokio::test]
async fn a_fork_over_the_quota_is_a_form_error() {
    let gq = Instance::new().await;
    let source = gq.ctx.resolve_repo("alice/web").await.unwrap().unwrap();
    let (mut config, etag) = source.remote.get_repo_config().await.unwrap();
    config.pack_bytes = 500;
    let _ = gitquarry_core::storage::settings::put_repo_config(
        gq.ctx.backend().as_ref(),
        source.uid.as_str(),
        &config,
        etag.as_deref(),
        &gq.ctx.cipher,
    )
    .await
    .unwrap();
    let _ =
        gitquarry_core::auth::domain::user::set_storage_quota(&gq.ctx, "alice", Some(499), gitquarry_i18n::Locale::En)
            .await
            .unwrap();

    let page = gq.fork_into("alice", false).await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("499") && page.body.contains("web2"), "{}", page.body);
    assert!(gq.ctx.resolve_repo("alice/web2").await.unwrap().is_none());
}
