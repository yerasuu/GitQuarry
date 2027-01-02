//! The time logged on each issue, kept in memory for a moment: an issue's page reads
//! every entry it has, for anybody who opens it, after listing those of the whole repo.
//!
//! Holds no permission decision, as [`super::listing`]: who may be told of an issue and
//! of which entries is settled on each answer ([`crate::domain::issue::time::list`]).

use super::listing::TTL;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_time::{self, ReadTime, TimeEntry, TimeKey};
use anyhow::Result;
use gitquarry_wire::Uid;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;
use tokio::sync::OnceCell;

/// What everything kept holds together. Past it the oldest repos go, the one just
/// read among them if it is too big by itself: whoever asked has its answer already.
const MAX_BYTES: usize = 64 * 1024 * 1024;

struct Keys {
    at: Instant,
    keys: Vec<TimeKey>,
}

/// One repo's, dropped all at once.
#[derive(Default)]
struct Kept {
    /// Empty while its listing runs; whoever asks meanwhile waits for it.
    keys: OnceCell<Keys>,
    /// By issue, each as [`Self::keys`] while its entries are read. Never older than
    /// that listing.
    issues: Mutex<HashMap<u64, Arc<OnceCell<Arc<ReadTime>>>>>,
    bytes: AtomicUsize,
}

#[derive(Default)]
pub(super) struct KeptTime {
    repos: Mutex<HashMap<Uid, Arc<Kept>>>,
}

/// A panic can't leave either map half-updated: each change to one is one insert or
/// remove.
fn lock<T>(map: &Mutex<T>) -> MutexGuard<'_, T> {
    map.lock().unwrap_or_else(PoisonError::into_inner)
}

fn size(read: &ReadTime) -> usize {
    let text = |entry: &TimeEntry| {
        let TimeEntry { person, day, note, .. } = entry;
        person.username.len() + person.uid.as_str().len() + day.len() + note.len() + entry.created_at.len()
    };
    let entries = read.entries.iter();
    entries
        .map(|(_key, entry)| size_of::<(TimeKey, TimeEntry)>() + text(entry))
        .sum()
}

impl KeptTime {
    fn slot(&self, uid: &Uid) -> Arc<Kept> {
        let mut repos = lock(&self.repos);
        repos.retain(|_, kept| match kept.keys.get() {
            Some(keys) => keys.at.elapsed() < TTL,
            // Nobody else holds it: its listing failed or its request went away.
            None => Arc::strong_count(kept) > 1,
        });
        Arc::clone(repos.entry(uid.clone()).or_default())
    }

    /// Every entry of issue `number`, as of some moment after the last write of this
    /// process that finished before this call, and at most [`TTL`] ago. Only for an
    /// answer to whoever may see the issue.
    ///
    /// # Errors
    ///
    /// The entries can't be listed, or one can't be read or decrypted; the next call
    /// tries again.
    pub(super) async fn of_issue(
        &self,
        state: &TrackerState,
        target: &TrackerTarget,
        number: u64,
    ) -> Result<Arc<ReadTime>> {
        let kept = self.slot(&target.uid);
        let backend = state.backend.as_ref();
        let listed = kept
            .keys
            .get_or_try_init(|| async {
                let keys = issue_time::list_keys(backend, &target.uid).await?;
                kept.bytes
                    .fetch_add(keys.len() * size_of::<TimeKey>(), Ordering::Relaxed);
                anyhow::Ok(Keys {
                    at: Instant::now(),
                    keys,
                })
            })
            .await?;
        // Nothing is kept for an issue without time, so that asking for many costs
        // no memory.
        let keys: Vec<TimeKey> = listed.keys.iter().filter(|key| key.issue == number).cloned().collect();
        if keys.is_empty() {
            self.shed();
            return Ok(Arc::default());
        }
        let issue = Arc::clone(lock(&kept.issues).entry(number).or_default());
        let read = issue
            .get_or_try_init(|| async {
                let read = issue_time::read(backend, &state.cipher, &target.uid, &keys).await?;
                kept.bytes.fetch_add(size(&read), Ordering::Relaxed);
                anyhow::Ok(Arc::new(read))
            })
            .await?;
        self.shed();
        Ok(Arc::clone(read))
    }

    /// Drops the oldest repos until the rest fit [`MAX_BYTES`].
    fn shed(&self) {
        let mut repos = lock(&self.repos);
        let mut held: Vec<_> = repos
            .iter()
            .filter_map(|(uid, kept)| Some((kept.keys.get()?.at, kept.bytes.load(Ordering::Relaxed), uid.clone())))
            .collect();
        let mut total: usize = held.iter().map(|(_, bytes, _)| bytes).sum();
        if total <= MAX_BYTES {
            return;
        }
        held.sort_unstable_by_key(|(at, ..)| *at);
        for (_, bytes, uid) in held {
            if total <= MAX_BYTES {
                break;
            }
            repos.remove(&uid);
            total -= bytes;
        }
    }

    /// As [`super::listing::IssueListings::forget`], which calls it.
    pub(super) fn forget(&self, uid: Option<&Uid>) {
        let mut repos = lock(&self.repos);
        match uid {
            Some(uid) => {
                repos.remove(uid);
            }
            None => repos.clear(),
        }
    }
}
