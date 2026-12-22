//! How often, and how many at once, this server fetches from linked peers
//! (federation layer 2). A browse or fork of a peer's repo is what starts a
//! fetch, so without these a visitor sets the pace of this server's
//! outbound git traffic and of the disk it fills.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};

/// Peer fetches running at once, across every peer and repo: each is a git
/// process, a connection and up to a pack's worth of disk.
const MAX_CONCURRENT_PEER_FETCHES: usize = 4;

/// Of those, how many are a second fetch from a peer that already runs one,
/// across every peer. A peer that answers slowly, or not at all, keeps its
/// slots until the fetch is given up on, and must not keep the other peers'
/// repos from being fetched meanwhile: with one each and a single spare, it
/// takes three such peers, not two, to hold them all.
const MAX_SECOND_FETCHES: usize = 1;

/// How long a request waits for one of those before giving up with
/// [`PeerFetchBusy`].
const PEER_FETCH_QUEUE_WAIT: Duration = Duration::from_secs(30);

/// A peer mirror fetched, or tried, this recently is served as it is.
/// Bounds the fetches of one repo to one per interval however many people
/// open it, and gives a failing peer the same pace as a working one.
pub const PEER_REFETCH_INTERVAL: Duration = Duration::from_secs(60);

/// Mirrors kept for one peer. The browse view only fetches repos the peer
/// lists, so this is a backstop against a peer listing thousands.
pub const MAX_MIRRORS_PER_PEER: usize = 256;

/// Process-wide on purpose: the limit is on this server's git processes and
/// connections, which every `AppContext` in the process shares.
static PEER_FETCH_SLOTS: Semaphore = Semaphore::const_new(MAX_CONCURRENT_PEER_FETCHES);

static SECOND_FETCH_SLOTS: Semaphore = Semaphore::const_new(MAX_SECOND_FETCHES);

/// Each peer's own slot, by the name it is linked under, while it is taken or
/// waited for.
static PER_PEER_SLOTS: LazyLock<Mutex<HashMap<String, Arc<Semaphore>>>> = LazyLock::new(Mutex::default);

/// Written into a peer mirror when a fetch into it starts; its mtime is the
/// time of the last attempt.
const FETCH_MARKER: &str = "gitquarry-peer-fetch";

/// Every fetch slot, or every one open to this peer, stayed taken for the whole wait: the server is
/// busy, not the peer broken, so the caller can answer "try again later".
#[derive(Debug)]
pub struct PeerFetchBusy;

impl std::fmt::Display for PeerFetchBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("too many fetches from peers are already running, try again later")
    }
}

impl std::error::Error for PeerFetchBusy {}

/// What a peer's fetch counts against besides the shared slots.
enum PeerShare {
    Own { _slot: OwnedSemaphorePermit },
    Second { _slot: SemaphorePermit<'static> },
}

/// The right to run one fetch from a peer, until dropped.
pub(super) struct FetchSlot {
    _share: PeerShare,
    _any: SemaphorePermit<'static>,
}

fn peer_slot(label: &str) -> Arc<Semaphore> {
    let mut peers = PER_PEER_SLOTS.lock().unwrap_or_else(PoisonError::into_inner);
    // Unlinked and renamed peers would otherwise stay for as long as the
    // process runs; one in use has a permit or a waiter holding its `Arc`.
    peers.retain(|_, slots| Arc::strong_count(slots) > 1);
    Arc::clone(
        peers
            .entry(label.to_owned())
            .or_insert_with(|| Arc::new(Semaphore::new(1))),
    )
}

/// # Errors
///
/// [`PeerFetchBusy`] when no slot frees up within the wait.
pub(super) async fn fetch_slot(label: &str) -> Result<FetchSlot> {
    // The peer's share first: queueing for it must not hold a shared slot.
    let slot = async {
        let share = tokio::select! {
            biased;
            own = peer_slot(label).acquire_owned() => PeerShare::Own { _slot: own.ok()? },
            second = SECOND_FETCH_SLOTS.acquire() => PeerShare::Second { _slot: second.ok()? },
        };
        let any = PEER_FETCH_SLOTS.acquire().await.ok()?;
        Some(FetchSlot {
            _share: share,
            _any: any,
        })
    };
    tokio::time::timeout(PEER_FETCH_QUEUE_WAIT, slot)
        .await
        .ok()
        .flatten()
        .ok_or_else(|| PeerFetchBusy.into())
}

/// Whether `bare_repo` was fetched, or tried, within [`PEER_REFETCH_INTERVAL`].
pub(super) async fn fetched_recently(bare_repo: &Path) -> bool {
    tokio::fs::metadata(bare_repo.join(FETCH_MARKER))
        .await
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|age| age < PEER_REFETCH_INTERVAL)
}

pub(super) async fn mark_fetch_attempt(bare_repo: &Path) -> Result<()> {
    tokio::fs::write(bare_repo.join(FETCH_MARKER), b"")
        .await
        .with_context(|| format!("marking a fetch into {}", bare_repo.display()))
}

/// Bare repos under `peer_root` (`_remote/<peer>`), found by their `HEAD`.
pub async fn count_mirrors(peer_root: &Path) -> usize {
    let mut count = 0;
    let mut stack = vec![peer_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if tokio::fs::try_exists(dir.join("HEAD")).await.unwrap_or(false) {
            count += 1;
            continue;
        }
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.file_type().await.is_ok_and(|ft| ft.is_dir()) {
                stack.push(entry.path());
            }
        }
    }
    count
}
