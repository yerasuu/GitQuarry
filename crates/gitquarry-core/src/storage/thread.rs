//! Append-only, chronologically-keyed thread storage — shared by
//! `merge_requests` (comments, reviews) and the `gitquarry-tracker` crate's
//! own issue-comment storage. Extracted from `merge_requests` once a second
//! real consumer (issues) needed the exact same pattern; not a speculative
//! abstraction, a hoist. `pub`, not `pub(super)`: issues moved into
//! `gitquarry-tracker` (`docs/tracker-binary-split-concept.md`), a separate
//! crate, so `pub(super)` visibility (module-local to this crate) is no
//! longer enough for that consumer to reach these.

use super::undecodable::{Undecodable, is_undecodable};
use super::{Backend, Cas};
use crate::crypto::Cipher;
use anyhow::{Context, Result, bail};
use futures::stream::{self, StreamExt};
use gitquarry_wire::PartialListing;
use s3db::Collection;
use serde::Serialize;
use std::sync::Arc;

/// Same timestamp+random key scheme as `storage::audit::entry_key`, but
/// nanosecond- rather than millisecond-precision: two comments posted back
/// to back (a fast reviewer, or a test) routinely land in the same
/// millisecond, and audit's own random-suffix tiebreak on a tie is only
/// acceptable there because nothing asserts a strict order across it —
/// here, thread order is the entire point, so the timestamp itself needs
/// fine enough resolution that a same-repo tie essentially never happens in
/// practice, with the random suffix only as a last-resort tiebreak.
fn thread_key(at_nanos: u128) -> String {
    format!("{at_nanos:032}-{:08x}", rand::random::<u32>())
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

/// Appends `value` under a fresh [`thread_key`]. Shared by every append-only,
/// chronologically-keyed collection hanging off an MR or issue, with the same
/// "a `Cas::Conflict` here can only mean a key collision" contract.
pub async fn append_to_thread<T: Serialize + Sync>(
    collection: &Collection,
    backend: &dyn Backend,
    cipher: &Cipher,
    value: &T,
    what: &str,
) -> Result<()> {
    let key = thread_key(now_nanos());
    match collection.put(backend, cipher, &key, value, None).await? {
        Cas::Ok => Ok(()),
        Cas::Conflict => {
            bail!("key collision writing a {what} (nanos+random collision, extremely unlikely)")
        }
    }
}

/// Every object in an append-only thread collection, oldest first, fetched
/// concurrently but re-sorted by the original (already-chronological)
/// listing order rather than by completion order — same reasoning as
/// `storage::audit::list_recent`. Each entry keeps its own storage key:
/// `mirror::external`'s Track B MR sync needs a stable per-comment identity
/// (`ExternalPrLink::synced_local_comment_keys`), and neither `MrComment` nor
/// `MrReview` carries an id of its own on the wire.
pub async fn list_thread<T: serde::de::DeserializeOwned + Default + Send + 'static>(
    collection: Collection,
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
) -> Result<Vec<(String, T)>> {
    Ok(scan_thread(collection, backend, cipher, Undecodable::Fail).await?.items)
}

/// [`list_thread`] for a page that shows the thread: an entry that was
/// decrypted but can't be parsed is logged and counted instead of failing the
/// rest. The caller must show the count, and anything that decides a write on
/// the thread must use [`list_thread`].
///
/// # Errors
///
/// As [`list_thread`] for anything else, a failed decrypt included.
pub async fn list_readable_thread<T: serde::de::DeserializeOwned + Default + Send + 'static>(
    collection: Collection,
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
) -> Result<PartialListing<(String, T)>> {
    scan_thread(collection, backend, cipher, Undecodable::Skip).await
}

async fn scan_thread<T: serde::de::DeserializeOwned + Default + Send + 'static>(
    collection: Collection,
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    undecodable: Undecodable,
) -> Result<PartialListing<(String, T)>> {
    let names = collection.list_names(backend.as_ref()).await?;

    let mut set = tokio::task::JoinSet::new();
    for (index, name) in names.into_iter().enumerate() {
        let collection = collection.clone();
        let backend = Arc::clone(backend);
        let cipher = Arc::clone(cipher);
        set.spawn(async move {
            let result = collection.get::<T>(backend.as_ref(), &cipher, &name).await;
            (index, name, result)
        });
    }
    let mut found = Vec::new();
    let mut unreadable = 0;
    while let Some(result) = set.join_next().await {
        let (index, key, read) = result.context("a thread read task failed")?;
        match read {
            // An entry deleted between the listing and the read is a
            // legitimate race; one that fails to open is not, and must not
            // shorten the thread unannounced.
            Ok((value, _etag)) => found.extend(value.map(|value| (index, key, value))),
            Err(e) if undecodable == Undecodable::Skip && is_undecodable(&e) => {
                tracing::warn!(target: "gitquarry_core::storage::thread", entry = %key, error = %format!("{e:#}"), "a thread entry can't be parsed; left out of a listing");
                unreadable += 1;
            }
            Err(e) => return Err(e.context(format!("reading thread entry {key}"))),
        }
    }
    found.sort_unstable_by_key(|(index, _, _)| *index);
    Ok(PartialListing {
        items: found.into_iter().map(|(_, key, value)| (key, value)).collect(),
        unreadable,
    })
}

/// How much of a listing [`list_newest_readable`] gives.
pub struct TailLimit {
    pub entries: usize,
    /// Of the entries as JSON.
    pub bytes: usize,
}

/// The end of a thread, as [`list_newest_readable`] gives it.
pub struct ThreadTail<T> {
    /// Oldest first, or in the order of the names [`read_within`] was given.
    pub items: Vec<T>,
    /// Entries that can't be parsed, among those that were read.
    pub unreadable: usize,
    /// Entries left out for `limit`, damaged or not.
    pub omitted: usize,
}

/// Entries [`read_within`] reads at once, and so holds beyond the
/// ones it keeps.
const TAIL_READS: usize = 32;

/// The newest entries of a thread that fit in `limit`, for an answer that has
/// no second page. Unlike [`list_readable_thread`] it doesn't read the rest,
/// so a thread anyone can add to costs no more than `limit` to show, its
/// names aside. The first entry that doesn't fit ends it, so what is left out
/// is always the oldest.
///
/// # Errors
///
/// As [`list_readable_thread`].
pub async fn list_newest_readable<T: Serialize + serde::de::DeserializeOwned + Default>(
    collection: Collection,
    backend: &dyn Backend,
    cipher: &Cipher,
    limit: TailLimit,
) -> Result<ThreadTail<T>> {
    let mut names = collection.list_names(backend).await?;
    names.reverse();
    let mut tail = read_within(&collection, names, backend, cipher, limit).await?;
    tail.items.reverse();
    Ok(tail)
}

/// The first of `names`, in their order, that fit in `limit`, reading none of
/// the rest: what [`list_newest_readable`] is made of, for records whose names
/// sort some other way.
///
/// # Errors
///
/// As [`list_readable_thread`].
pub(super) async fn read_within<T: Serialize + serde::de::DeserializeOwned + Default>(
    collection: &Collection,
    names: Vec<String>,
    backend: &dyn Backend,
    cipher: &Cipher,
    limit: TailLimit,
) -> Result<ThreadTail<T>> {
    let mut omitted = names.len();
    let mut reads = stream::iter(names.into_iter().take(limit.entries))
        .map(|key| async move {
            let read = collection.get::<T>(backend, cipher, &key).await;
            (key, read)
        })
        .buffered(TAIL_READS);
    let mut items = Vec::new();
    let mut unreadable = 0;
    let mut room = limit.bytes;
    while let Some((key, read)) = reads.next().await {
        match read {
            Ok((Some(value), _etag)) => {
                let len = serde_json::to_vec(&value).context("measuring a listed record")?.len() + 1;
                let Some(left) = room.checked_sub(len) else {
                    break;
                };
                room = left;
                items.push(value);
            }
            // Deleted since the listing, as in `scan_thread`.
            Ok((None, _etag)) => {}
            Err(e) if is_undecodable(&e) => {
                let record = collection.key(&key).unwrap_or(key);
                tracing::warn!(target: "gitquarry_core::storage::thread", %record, error = %format!("{e:#}"), "a record can't be parsed; left out of a listing");
                unreadable += 1;
            }
            Err(e) => return Err(e.context(format!("reading listed record {key}"))),
        }
        omitted -= 1;
    }
    Ok(ThreadTail {
        items,
        unreadable,
        omitted,
    })
}
