//! A bucket where another request lands at one chosen moment, for a race that
//! can't be hit by timing alone.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, REPOS_PREFIX};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The call an [`Interrupted`] bucket is interrupted at.
#[derive(Clone, Copy, PartialEq)]
pub enum Before {
    /// Of the whole object, not as a file.
    Get,
    /// Of the whole object as a file, which is how a read past the caches asks.
    Download,
    Put,
    /// To any key that starts with the one given: the uid of what is being
    /// created isn't known beforehand.
    PutUnder,
    /// Conditional or not.
    Delete,
    /// Of a file, to any key that starts with the one given: a pack's name isn't
    /// known beforehand.
    Upload,
}

type Condition = Box<dyn Fn() -> bool + Send + Sync>;
type Action = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

/// The bucket it wraps, where `action` happens right before the first `call`
/// on `key`: another request landing between a read and the write based on it.
pub struct Interrupted {
    inner: Arc<dyn Backend>,
    call: Before,
    key: String,
    skips: usize,
    calls: AtomicUsize,
    when: Option<Condition>,
    action: tokio::sync::Mutex<Option<Action>>,
}

impl Interrupted {
    pub fn new(
        inner: Arc<dyn Backend>,
        call: Before,
        key: impl Into<String>,
        action: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        Self {
            inner,
            call,
            key: key.into(),
            skips: 0,
            calls: AtomicUsize::new(0),
            when: None,
            action: tokio::sync::Mutex::new(Some(Box::pin(action))),
        }
    }

    /// Lets that many of the calls go by before the one `action` precedes.
    pub fn skipping(self, calls: usize) -> Self {
        Self { skips: calls, ..self }
    }

    /// Lets the calls go by until `condition` holds.
    pub fn when(self, condition: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            when: Some(Box::new(condition)),
            ..self
        }
    }

    /// Whether the action has run.
    pub async fn happened(&self) -> bool {
        self.action.lock().await.is_none()
    }

    async fn reached(&self, call: Before, key: &str) {
        let on_key = match call {
            Before::Upload | Before::PutUnder => key.starts_with(&self.key),
            Before::Get | Before::Download | Before::Put | Before::Delete => key == self.key,
        };
        if call == self.call && on_key && self.when.as_ref().is_none_or(|holds| holds()) {
            if self.calls.fetch_add(1, Ordering::SeqCst) < self.skips {
                return;
            }
            let action = self.action.lock().await.take();
            if let Some(action) = action {
                // In a task of its own: as part of the request it would write through
                // the backend that is scoped to it, as no other request does.
                tokio::spawn(action).await.expect("what interrupts the request");
            }
        }
    }
}

/// `ctx`'s bucket as a server with its files under `scratch` sees it, where
/// another process archives the repo right before the first look at its config
/// past the caches once `when` holds.
pub fn archived_meanwhile(
    ctx: &AppContext,
    uid: &Uid,
    scratch: &Path,
    when: impl Fn() -> bool + Send + Sync + 'static,
) -> (AppContext, ResolvedRepo, Arc<Interrupted>) {
    changed_meanwhile(ctx, uid, scratch, when, |ctx, repo| async move {
        crate::set_archived(&ctx, &repo, true).await;
    })
}

/// [`archived_meanwhile`], but the other process deletes the repo.
pub fn deleted_meanwhile(
    ctx: &AppContext,
    uid: &Uid,
    scratch: &Path,
    when: impl Fn() -> bool + Send + Sync + 'static,
) -> (AppContext, ResolvedRepo, Arc<Interrupted>) {
    changed_meanwhile(ctx, uid, scratch, when, |ctx, repo| async move {
        gitquarry_core::domain::repo::delete(&ctx, &repo, "")
            .await
            .expect("deleting the repo");
    })
}

/// [`archived_meanwhile`], but the other process does `change`, given the repo as
/// it sees it.
pub fn changed_meanwhile<C: Future<Output = ()> + Send + 'static>(
    ctx: &AppContext,
    uid: &Uid,
    scratch: &Path,
    when: impl Fn() -> bool + Send + Sync + 'static,
    change: impl FnOnce(AppContext, ResolvedRepo) -> C,
) -> (AppContext, ResolvedRepo, Arc<Interrupted>) {
    let resolved = |ctx: &AppContext| ResolvedRepo {
        remote: ctx.remote_for_uid(uid),
        uid: uid.clone(),
    };
    let instance = |backend: Arc<dyn Backend>, dir: &str| AppContext {
        backend,
        cipher: Arc::clone(&ctx.cipher),
        ..crate::ctx(&scratch.join(dir))
    };
    let elsewhere = instance(Arc::clone(&ctx.backend), "elsewhere");
    let there = resolved(&elsewhere);
    let changing = Interrupted::new(
        Arc::clone(&ctx.backend),
        Before::Download,
        format!("{REPOS_PREFIX}/{uid}/.conf/config.json"),
        change(elsewhere, there),
    );
    let changing = Arc::new(changing.when(when));
    let server = instance(Arc::clone(&changing) as Arc<dyn Backend>, "server");
    let repo = resolved(&server);
    (server, repo, changing)
}

impl std::fmt::Debug for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Interrupted").field("key", &self.key).finish()
    }
}

#[async_trait::async_trait]
impl Backend for Interrupted {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.reached(Before::Get, key).await;
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.reached(Before::Put, key).await;
        self.reached(Before::PutUnder, key).await;
        self.inner.put_cas(key, body, expected_etag).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.reached(Before::Delete, key).await;
        self.inner.delete(key).await
    }
    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.reached(Before::Delete, key).await;
        self.inner.delete_cas(key, expected_etag).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }
    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.reached(Before::Upload, key).await;
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.reached(Before::Download, key).await;
        self.inner.get_stream(key, dest).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
