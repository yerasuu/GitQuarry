//! The per-repo read/write locks over the local mirrors.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock as AsyncRwLock};

/// A lock per repo. The local mirror (`mirrors_root/<repo>`) is shared
/// state, but only *mutating* it conflicts: `git init`, a pack download and
/// `update-ref` must not run twice over the same directory at once, while
/// any number of `git log`/`ls-tree`/`upload-pack` readers over an
/// unchanging directory are fine together.
///
/// Hence a read/write lock rather than the plain mutex this used to be:
/// under that mutex a page holding the lock for its whole render blocked
/// every other view of the same repo, measured at 11ms → 920ms for a fast
/// page opened while a slow one was in flight.
#[derive(Debug, Default)]
pub struct Locks {
    inner: Mutex<HashMap<String, Arc<AsyncRwLock<()>>>>,
}

impl Locks {
    /// Exclusive: nothing else touches this repo's mirror while the guard
    /// lives. What every mutation (push, sync, eviction, MR merge) takes.
    pub async fn lock(&self, repo: &str) -> OwnedRwLockWriteGuard<()> {
        self.entry(repo).write_owned().await
    }

    /// Shared: other readers of the same mirror proceed concurrently, no
    /// writer can start. Whether the mirror is fit to be read has to be
    /// checked with the guard held: that it matches the bucket
    /// ([`AppContext::open_mirror_read`]), or for a peer's that its last
    /// fetch is complete ([`AppContext::open_existing_remote_mirror`]).
    ///
    /// [`AppContext::open_mirror_read`]: super::AppContext::open_mirror_read
    /// [`AppContext::open_existing_remote_mirror`]: super::AppContext::open_existing_remote_mirror
    pub async fn lock_shared(&self, repo: &str) -> OwnedRwLockReadGuard<()> {
        self.entry(repo).read_owned().await
    }

    /// Whether [`Self::lock`] would have to wait right now.
    pub(crate) fn is_taken(&self, repo: &str) -> bool {
        let map = self.inner.lock().expect("locks mutex poisoned");
        map.get(repo).is_some_and(|lock| lock.try_write().is_err())
    }

    fn entry(&self, repo: &str) -> Arc<AsyncRwLock<()>> {
        // The sync Mutex only protects the HashMap; it's never held across
        // an await, so it can't deadlock with the async one.
        let mut map = self.inner.lock().expect("locks mutex poisoned");
        // Repos nobody is using (only the map's own ref left) get dropped:
        // without this the map grows with every distinct path requested.
        map.retain(|_, m| Arc::strong_count(m) > 1);
        Arc::clone(map.entry(repo.to_string()).or_default())
    }
}
