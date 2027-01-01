//! Append-only, chronologically-keyed thread storage for issue comments —
//! duplicated from `gitquarry_core::storage::thread` rather than depending
//! on `gitquarry-core` for it (`docs/tracker-binary-split-concept.md`'s own
//! "cheap to duplicate a few lines" reasoning): fully generic over
//! `s3db::Backend`/`s3db_crypto::Cipher`/`s3db::Collection`, no
//! `gitquarry-core`-specific logic at all.

use super::scan::{Entries, Undecodable, read_entries};
use anyhow::{Result, bail};
use gitquarry_wire::Uid;
use gitquarry_wire::time::unix_nanos;
use s3db::{Backend, Cas, Collection};
use s3db_crypto::Cipher;
use serde::Serialize;
use serde::de::DeserializeOwned;

pub(super) fn thread_key(at_nanos: u128) -> String {
    format!("{at_nanos:032}-{:08x}", rand::random::<u32>())
}

/// Appends `value` under a fresh [`thread_key`] — same "a `Cas::Conflict`
/// here can only mean a key collision" contract as core's own. Gives the key
/// back: it is the entry's only id.
pub async fn append_to_thread<T: Serialize + Sync>(
    collection: &Collection,
    backend: &dyn Backend,
    cipher: &Cipher,
    value: &T,
    what: &str,
) -> Result<String> {
    let key = thread_key(unix_nanos());
    match collection.put(backend, cipher, &key, value, None).await? {
        Cas::Ok => Ok(key),
        Cas::Conflict => {
            bail!("key collision writing a {what} (nanos+random collision, extremely unlikely)")
        }
    }
}

/// One append-only thread of `uid`; `what` names an entry of it in logs and
/// errors.
pub(super) struct Thread<'a> {
    pub(super) collection: Collection,
    pub(super) uid: &'a Uid,
    pub(super) what: String,
}

/// Every object of `thread`, oldest first, each with its key and its etag.
///
/// # Errors
///
/// As [`read_entries`].
pub(super) async fn list_thread<T: DeserializeOwned + Default>(
    thread: Thread<'_>,
    backend: &dyn Backend,
    cipher: &Cipher,
    undecodable: Undecodable,
) -> Result<Entries<T>> {
    let names = thread.collection.list_names(backend).await?;
    let Thread { collection, uid, what } = &thread;
    read_entries(collection, names, backend, cipher, uid, what, undecodable).await
}

/// The newest `max` objects of a thread, still oldest first, and whether
/// older ones were left out. Only the kept objects are fetched, so a thread
/// that grows without bound costs one listing plus at most `max` gets.
///
/// # Errors
///
/// As [`read_entries`].
pub(super) async fn list_thread_tail<T: DeserializeOwned + Default>(
    thread: Thread<'_>,
    backend: &dyn Backend,
    cipher: &Cipher,
    max: usize,
    undecodable: Undecodable,
) -> Result<(Entries<T>, bool)> {
    let mut names = thread.collection.list_names(backend).await?;
    let truncated = names.len() > max;
    names.drain(..names.len().saturating_sub(max));
    let Thread { collection, uid, what } = &thread;
    let found = read_entries(collection, names, backend, cipher, uid, what, undecodable).await?;
    Ok((found, truncated))
}
