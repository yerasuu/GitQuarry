//! `/_profile/<name>` reads as much from the bucket for a name nobody has as
//! for an account with nothing to show: on S3 each read is a round trip, so
//! fewer of them would answer measurably sooner and tell which names exist.

use axum::http::StatusCode;
use gitquarry_core::app::AppContext;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::{Session, account, ctx};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug)]
struct CountingBackend {
    inner: Arc<dyn Backend>,
    gets: AtomicUsize,
    lists: AtomicUsize,
}

impl CountingBackend {
    /// The `(gets, lists)` since the last call.
    fn take(&self) -> (usize, usize) {
        (
            self.gets.swap(0, Ordering::SeqCst),
            self.lists.swap(0, Ordering::SeqCst),
        )
    }
}

#[async_trait::async_trait]
impl Backend for CountingBackend {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.gets.fetch_add(1, Ordering::SeqCst);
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
        self.lists.fetch_add(1, Ordering::SeqCst);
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
async fn an_unknown_name_costs_the_same_reads_as_an_account_with_nothing_public() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx(dir.path());
    account(&ctx, "empty", None).await;
    let alice = account(&ctx, "alice", None).await;
    // With a display name, or the first listing would also write one.
    gitquarry_core::domain::repo::create(
        &ctx,
        "alice/secret",
        Some("secret".to_string()),
        Some(OwnerRef::User(alice.uid)),
        None,
        Visibility::Private,
    )
    .await
    .unwrap()
    .unwrap();

    let counting = Arc::new(CountingBackend {
        inner: Arc::clone(&ctx.backend),
        gets: AtomicUsize::new(0),
        lists: AtomicUsize::new(0),
    });
    let app = gitquarry_webui::webui::router(Arc::new(AppContext {
        backend: Arc::clone(&counting) as Arc<dyn Backend>,
        ..ctx
    }));
    let cost = async |name: &str| {
        counting.take();
        let page = Session::get_as(&app, &format!("/_profile/{name}"), None).await;
        assert_eq!(page.status, StatusCode::OK, "{name}: {}", page.body);
        counting.take()
    };

    // Whatever the process loads once is loaded here, not in what is compared.
    cost("warm-up").await;
    let unknown = cost("nobody").await;
    assert_eq!(cost("empty").await, unknown, "an account with no repos");
    assert_eq!(cost("alice").await, unknown, "an account with one private repo");
}
