//! How often, and how many at once, this server fetches from linked peers
//! (federation layer 2). A browse or fork of a peer's repo is what starts a
//! fetch, so without these a visitor sets the pace of this server's
//! outbound git traffic and of the disk it fills.

use crate::git;
use crate::git::remote_output::RemoteFlood;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};
use tokio::time::Instant;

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

/// A peer mirror fetched this recently is served as it is. Bounds the
/// fetches of one repo to one per interval however many people open it. A
/// refresh that failed without changing the mirror counts too, so a peer that
/// is down gets the same pace as a working one.
pub const PEER_REFETCH_INTERVAL: Duration = Duration::from_secs(60);

/// A fetch that fails, or whose caller goes away, after holding its slot for
/// this long keeps its peer from getting another for as long as it held that
/// one. Otherwise a peer that
/// stalls takes the slot back at once, one repo after another; this way it
/// has one at most half the time. Under every limit that ends a stalled run,
/// and over what a repo the peer doesn't have takes to be refused. A peer that
/// floods git fails sooner than this, and waits this long all the same: each
/// try costs a gigabyte of memory.
const SLOW_FAILURE: Duration = Duration::from_secs(30);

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

/// When each peer that failed slowly may be fetched from again, by the name it
/// is linked under.
static RESTING_PEERS: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Mutex::default);

/// In a peer mirror while its content is what a fetch that ended left; its
/// mtime is when. Removed before each fetch rather than written over: a fetch
/// can end without running another line of ours (its caller's future dropped,
/// the process killed), and may have written only part of the refs by then.
const FETCHED_MARKER: &str = "gitquarry-peer-fetched";

/// Every fetch slot, or every one open to this peer, stayed taken for the
/// whole wait, or the peer lost its turn by stalling or flooding ([`SLOW_FAILURE`]): no
/// fetch was tried, so the caller can answer "try again later".
#[derive(Debug)]
pub struct PeerFetchBusy;

impl std::fmt::Display for PeerFetchBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("too many fetches from peers are running, or this peer's last one went wrong, try again later")
    }
}

impl std::error::Error for PeerFetchBusy {}

/// What a peer's fetch counts against besides the shared slots.
enum PeerShare {
    Own { _slot: OwnedSemaphorePermit },
    Second { _slot: SemaphorePermit<'static> },
}

/// The right to run one fetch from a peer, until dropped.
pub(super) struct FetchSlot<'a> {
    label: &'a str,
    _share: PeerShare,
    _any: SemaphorePermit<'static>,
}

impl FetchSlot<'_> {
    /// Runs `fetch`, and makes the peer wait if it fails slowly or by flooding
    /// git ([`RemoteFlood`]), or is dropped after as long as a slow failure.
    pub(super) async fn run<T>(&self, fetch: impl Future<Output = Result<T>>) -> Result<T> {
        let mut turn = Turn {
            label: self.label,
            started: Instant::now(),
            end: TurnEnd::Failed,
        };
        let fetched = fetch.await;
        if let Err(e) = &fetched {
            if e.chain().any(|cause| cause.is::<RemoteFlood>()) {
                turn.end = TurnEnd::Flooded;
            }
        } else {
            turn.end = TurnEnd::Fetched;
        }
        fetched
    }
}

enum TurnEnd {
    Fetched,
    Failed,
    Flooded,
}

/// A peer's use of a slot, settled on drop: a visitor who leaves drops the
/// fetch, and a peer that stalls would otherwise get its slot back at once
/// for as long as its visitors don't wait for the failure.
struct Turn<'a> {
    label: &'a str,
    started: Instant,
    /// [`TurnEnd::Failed`] until the fetch says otherwise.
    end: TurnEnd,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let held = match self.end {
            TurnEnd::Fetched => return,
            TurnEnd::Failed => self.started.elapsed(),
            TurnEnd::Flooded => self.started.elapsed().max(SLOW_FAILURE),
        };
        if held < SLOW_FAILURE {
            return;
        }
        let mut resting = RESTING_PEERS.lock().unwrap_or_else(PoisonError::into_inner);
        resting.retain(|_, until| *until > Instant::now());
        // The peer's other fetch may have failed too, after longer.
        let until = resting.entry(self.label.to_owned()).or_insert_with(Instant::now);
        *until = (*until).max(Instant::now() + held);
    }
}

fn refuse_resting(label: &str) -> Result<()> {
    let resting = RESTING_PEERS.lock().unwrap_or_else(PoisonError::into_inner);
    if resting.get(label).is_some_and(|until| *until > Instant::now()) {
        return Err(PeerFetchBusy.into());
    }
    Ok(())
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
/// [`PeerFetchBusy`] when no slot frees up within the wait, or the peer has to
/// wait after a slow failure or a flood.
pub(super) async fn fetch_slot(label: &str) -> Result<FetchSlot<'_>> {
    refuse_resting(label)?;
    // The peer's share first: queueing for it must not hold a shared slot.
    let slot = async {
        let share = tokio::select! {
            biased;
            own = peer_slot(label).acquire_owned() => PeerShare::Own { _slot: own.ok()? },
            second = SECOND_FETCH_SLOTS.acquire() => PeerShare::Second { _slot: second.ok()? },
        };
        let any = PEER_FETCH_SLOTS.acquire().await.ok()?;
        Some(FetchSlot {
            label,
            _share: share,
            _any: any,
        })
    };
    let slot = tokio::time::timeout(PEER_FETCH_QUEUE_WAIT, slot)
        .await
        .ok()
        .flatten()
        .ok_or(PeerFetchBusy)?;
    // The fetch this one queued behind may be the one that failed.
    refuse_resting(label)?;
    Ok(slot)
}

/// Whether `bare_repo` holds the whole of what the peer had when it was last
/// fetched. Nothing may be read from a peer mirror that doesn't: it can be
/// empty or miss refs. Only stable under the mirror's lock.
pub(crate) async fn is_complete(bare_repo: &Path) -> bool {
    tokio::fs::try_exists(bare_repo.join(FETCHED_MARKER))
        .await
        .unwrap_or(false)
}

/// Whether `bare_repo` is complete and was fetched within
/// [`PEER_REFETCH_INTERVAL`]. Only stable under the mirror's lock.
pub(crate) async fn fetched_recently(bare_repo: &Path) -> bool {
    tokio::fs::metadata(bare_repo.join(FETCHED_MARKER))
        .await
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|age| age < PEER_REFETCH_INTERVAL)
}

/// Runs `fetch` into `bare_repo`, which is complete again only if it succeeds,
/// or if it fails having moved no ref of a mirror that was. The caller must
/// hold the mirror's exclusive lock.
pub(super) async fn track_fetch(bare_repo: &Path, fetch: impl Future<Output = Result<()>>) -> Result<()> {
    // A fetch that fails on a lock moves no ref, so the mirror would stay
    // complete and never be refreshed again.
    git::stale_locks::clear(bare_repo).await;
    let marker = bare_repo.join(FETCHED_MARKER);
    let before = if is_complete(bare_repo).await {
        let refs = git::list_refs_with_oids(bare_repo).await?;
        tokio::fs::remove_file(&marker)
            .await
            .with_context(|| format!("removing {}", marker.display()))?;
        Some(refs)
    } else {
        remove_abandoned_packs(bare_repo).await;
        None
    };
    let fetched = fetch.await;
    let unchanged = match (&fetched, before) {
        (Err(_), Some(before)) => git::list_refs_with_oids(bare_repo).await.is_ok_and(|now| now == before),
        _ => false,
    };
    if fetched.is_ok() || unchanged {
        tokio::fs::write(&marker, b"")
            .await
            .with_context(|| format!("writing {}", marker.display()))?;
    }
    fetched
}

/// Removes the temporary packs of a fetch that was cut, each up to the size
/// limit of a fetch. [`git::fetch_remote_url`] removes its own, but only when
/// it gets to return.
async fn remove_abandoned_packs(bare_repo: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(git::objects_pack_dir(bare_repo)).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry.file_name().to_string_lossy().starts_with("tmp_")
            && let Err(e) = tokio::fs::remove_file(entry.path()).await
        {
            tracing::warn!(path = %entry.path().display(), error = %e, "couldn't remove an abandoned pack");
        }
    }
}

/// Removes the mirror a peer flooded, whose lock the caller holds. Served as it
/// was, it would pass for the peer's repo when it no longer follows it, and
/// each further try could leave another pack that nothing uses in it.
pub(super) async fn discard_flooded(bare_repo: &Path) {
    if let Err(e) = tokio::fs::remove_dir_all(bare_repo).await {
        tracing::warn!(path = %bare_repo.display(), error = %e, "couldn't remove the mirror of a peer that flooded git");
    }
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
