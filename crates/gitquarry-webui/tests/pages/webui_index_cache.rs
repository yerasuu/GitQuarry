//! `/` keeps its user count and recent activity for a few seconds instead of
//! listing the bucket on every visit, and still filters that activity for
//! whoever is looking.

use axum::http::StatusCode;
use gitquarry_core::app::AppContext;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::{Backend, Cas, audit};
use gitquarry_test_support::Session;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Counts the LISTs under the two prefixes the page's sidebar and stats read.
#[derive(Debug)]
struct CountingBackend {
    inner: Arc<dyn Backend>,
    user_lists: AtomicUsize,
    audit_lists: AtomicUsize,
}

impl CountingBackend {
    fn lists(&self) -> (usize, usize) {
        (
            self.user_lists.load(Ordering::SeqCst),
            self.audit_lists.load(Ordering::SeqCst),
        )
    }
}

#[async_trait::async_trait]
impl Backend for CountingBackend {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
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
        if prefix.starts_with(".conf/users/") {
            self.user_lists.fetch_add(1, Ordering::SeqCst);
        } else if prefix.starts_with(".conf/audit") {
            self.audit_lists.fetch_add(1, Ordering::SeqCst);
        }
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

struct Instance {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    bucket: Arc<CountingBackend>,
    app: axum::Router,
}

impl Instance {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = gitquarry_test_support::ctx(dir.path());
        let bucket = Arc::new(CountingBackend {
            inner: Arc::clone(&base.backend),
            user_lists: AtomicUsize::new(0),
            audit_lists: AtomicUsize::new(0),
        });
        let ctx = Arc::new(AppContext {
            backend: Arc::clone(&bucket) as Arc<dyn Backend>,
            ..base
        });
        let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
        Self {
            _dir: dir,
            ctx,
            bucket,
            app,
        }
    }

    async fn released(&self, repo: &str, visibility: Visibility, tag: &str) {
        gitquarry_core::domain::repo::create(&self.ctx, repo, None, None, None, visibility)
            .await
            .unwrap()
            .unwrap();
        let target = format!("{repo}@{tag}");
        audit::record(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            "alice",
            "release.create",
            &target,
            None,
        )
        .await;
    }

    async fn index(&self, session: Option<&str>) -> String {
        let page = Session::get_as(&self.app, "/", session).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        page.body
    }
}

#[tokio::test]
async fn a_repeat_visit_lists_neither_users_nor_the_audit_log() {
    let site = Instance::new().await;
    gitquarry_test_support::user(&site.ctx, "alice", false).await;
    site.released("open", Visibility::Public, "v1-open").await;
    let first = site.index(None).await;
    assert!(first.contains("tagged v1-open"), "{first}");
    let after_first = site.bucket.lists();

    let second = site.index(None).await;

    assert!(second.contains("tagged v1-open"), "{second}");
    assert_eq!(site.bucket.lists(), after_first, "(user LISTs, audit LISTs)");
}

#[tokio::test]
async fn activity_cached_for_one_viewer_is_filtered_again_for_the_next() {
    let site = Instance::new().await;
    gitquarry_test_support::user(&site.ctx, "alice", false).await;
    site.released("open", Visibility::Public, "v1-open").await;
    site.released("members", Visibility::Limited, "v1-members").await;
    site.released("secret", Visibility::Private, "v1-secret").await;
    let session = Session::login(&site.app, "alice").await.cookie;

    // The member goes first, so whatever is cached was read on their visit.
    let member = site.index(Some(&session)).await;
    assert!(member.contains("tagged v1-members"), "{member}");
    let anonymous = site.index(None).await;

    assert!(anonymous.contains("tagged v1-open"), "{anonymous}");
    assert!(!anonymous.contains("v1-members"), "{anonymous}");
    assert!(!anonymous.contains("v1-secret"), "{anonymous}");
    assert!(!member.contains("v1-secret"), "{member}");
    // And the other way round: the anonymous visit narrowed nothing.
    assert!(site.index(Some(&session)).await.contains("tagged v1-members"));
}
