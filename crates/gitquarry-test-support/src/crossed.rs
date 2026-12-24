//! A bucket where a repo and an account or group that take one name at once
//! always see each other.

use gitquarry_core::storage::{Backend, Cas};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{Barrier, Notify};

/// The bucket it wraps, where the first write of a repo's claim on a name and the
/// first of an account's or a group's reservation of it both land before either is
/// answered, and the claim isn't released until the other side has looked for it:
/// each side finds the other one when it checks again.
#[derive(Debug)]
pub struct Crossed {
    inner: Arc<dyn Backend>,
    claim: String,
    reservation: String,
    both: Barrier,
    crossed: AtomicUsize,
    looked: Notify,
}

impl Crossed {
    /// `claim` and `reservation` are the keys of the two objects.
    pub fn new(inner: Arc<dyn Backend>, claim: impl Into<String>, reservation: impl Into<String>) -> Self {
        Self {
            inner,
            claim: claim.into(),
            reservation: reservation.into(),
            both: Barrier::new(2),
            crossed: AtomicUsize::new(0),
            looked: Notify::new(),
        }
    }

    /// Whether both writes have landed.
    pub fn happened(&self) -> bool {
        self.crossed.load(Ordering::SeqCst) >= 2
    }
}

#[async_trait::async_trait]
impl Backend for Crossed {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        let written = self.inner.put_cas(key, body, expected_etag).await;
        if (key == self.claim || key == self.reservation) && self.crossed.fetch_add(1, Ordering::SeqCst) < 2 {
            self.both.wait().await;
        }
        written
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }
    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        if key == self.claim {
            self.looked.notified().await;
        }
        self.inner.delete_cas(key, expected_etag).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        let listed = self.inner.list_prefix(prefix).await;
        if prefix == self.claim {
            self.looked.notify_one();
        }
        listed
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }
    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
