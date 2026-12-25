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

/// Every object in an append-only thread collection, oldest first: names sort
/// by the time they were made. Each entry keeps its own storage key:
/// `mirror::external`'s Track B MR sync needs a stable per-comment identity
/// (`ExternalPrLink::synced_local_comment_keys`), and neither `MrComment` nor
/// `MrReview` carries an id of its own on the wire.
pub async fn list_thread<T: serde::de::DeserializeOwned + Default>(
    collection: Collection,
    backend: &dyn Backend,
    cipher: &Cipher,
) -> Result<Vec<(String, T)>> {
    let names = collection.list_names(backend).await?;
    Ok(
        scan(&collection, names, "thread entry", backend, cipher, Undecodable::Fail)
            .await?
            .items,
    )
}

/// [`list_thread`] for a page that shows the thread: an entry that was
/// decrypted but can't be parsed is logged and counted instead of failing the
/// rest. The caller must show the count, and anything that decides a write on
/// the thread must use [`list_thread`].
///
/// # Errors
///
/// As [`list_thread`] for anything else, a failed decrypt included.
pub async fn list_readable_thread<T: serde::de::DeserializeOwned + Default>(
    collection: Collection,
    backend: &dyn Backend,
    cipher: &Cipher,
) -> Result<PartialListing<(String, T)>> {
    let names = collection.list_names(backend).await?;
    scan(&collection, names, "thread entry", backend, cipher, Undecodable::Skip).await
}

/// [`list_readable_thread`] for a caller that has to go through the whole
/// thread but keeps little of it: hands each entry to `visit`, oldest first,
/// and gives the count of those that can't be parsed. A thread is as long as
/// whoever may comment makes it, so holding all of it is worth avoiding.
///
/// # Errors
///
/// As [`list_readable_thread`], with the entries before the one that failed
/// already visited.
pub async fn visit_readable_thread<T: serde::de::DeserializeOwned + Default>(
    collection: Collection,
    backend: &dyn Backend,
    cipher: &Cipher,
    visit: impl FnMut(String, T),
) -> Result<usize> {
    let names = collection.list_names(backend).await?;
    visit_records(
        &collection,
        names,
        "thread entry",
        backend,
        cipher,
        Undecodable::Skip,
        visit,
    )
    .await
}

/// The records `names` of `collection`, in that order; `what` names one in an
/// error.
pub(super) async fn scan<T: serde::de::DeserializeOwned + Default>(
    collection: &Collection,
    names: Vec<String>,
    what: &str,
    backend: &dyn Backend,
    cipher: &Cipher,
    undecodable: Undecodable,
) -> Result<PartialListing<(String, T)>> {
    let mut items = Vec::with_capacity(names.len());
    let keep = |key, value| items.push((key, value));
    let unreadable = visit_records(collection, names, what, backend, cipher, undecodable, keep).await?;
    Ok(PartialListing { items, unreadable })
}

async fn visit_records<T: serde::de::DeserializeOwned + Default>(
    collection: &Collection,
    names: Vec<String>,
    what: &str,
    backend: &dyn Backend,
    cipher: &Cipher,
    undecodable: Undecodable,
    mut visit: impl FnMut(String, T),
) -> Result<usize> {
    let mut unreadable = 0;
    let mut reads = stream::iter(names)
        .map(|key| async move {
            let read = collection.get::<T>(backend, cipher, &key).await;
            (key, read)
        })
        .buffered(READS_AT_ONCE);
    while let Some((key, read)) = reads.next().await {
        match read {
            Ok((Some(value), _etag)) => visit(key, value),
            // An entry deleted between the listing and the read is a
            // legitimate race; one that fails to open is not, and must not
            // shorten the thread unannounced.
            Ok((None, _etag)) => {}
            Err(e) if undecodable == Undecodable::Skip && is_undecodable(&e) => {
                warn_undecodable(collection, &key, &e);
                unreadable += 1;
            }
            Err(e) => return Err(e.context(format!("reading {what} {key}"))),
        }
    }
    Ok(unreadable)
}

fn warn_undecodable(collection: &Collection, name: &str, error: &anyhow::Error) {
    let record = collection.key(name).unwrap_or_else(|_| name.to_string());
    tracing::warn!(target: "gitquarry_core::storage::thread", %record, error = %format!("{error:#}"), "a record can't be parsed; left out of a listing");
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

/// Records a listing reads at once. Each read under way holds a connection to
/// the bucket and its whole object, and how many there are to read is up to
/// whoever may write them.
const READS_AT_ONCE: usize = 32;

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
        .buffered(READS_AT_ONCE);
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
            // Deleted since the listing, as in `visit_records`.
            Ok((None, _etag)) => {}
            Err(e) if is_undecodable(&e) => {
                warn_undecodable(collection, &key, &e);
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
