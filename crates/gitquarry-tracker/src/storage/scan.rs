//! Reading every record of a collection for a listing.

use super::READ_CONCURRENCY;
use anyhow::Result;
use futures::stream::{self, StreamExt};
use gitquarry_wire::{PartialListing, Uid};
use s3db::{Backend, Collection};
use s3db_crypto::Cipher;
use serde::de::DeserializeOwned;

/// What [`read_all`] does with a record [`is_undecodable`] is about.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Undecodable {
    /// For anything that decides a write on what the scan returns.
    Fail,
    /// Count it and go on, for a listing shown to someone.
    Skip,
}

/// Whether a read failed only because the object, already fetched and
/// decrypted, doesn't hold the record expected there. False for a storage
/// error and for a failed decrypt, which `s3db` reports before it ever
/// parses.
fn is_undecodable(error: &anyhow::Error) -> bool {
    error.is::<rmp_serde::decode::Error>()
}

/// The records `names` of `uid`'s `collection`, in no particular order;
/// `what` names one in logs and errors. One deleted since it was listed is
/// left out uncounted.
///
/// # Errors
///
/// The first record that can't be read or decrypted, or, under
/// [`Undecodable::Fail`], parsed.
pub(super) async fn read_all<T: DeserializeOwned + Default>(
    collection: &Collection,
    names: Vec<String>,
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    what: &'static str,
    undecodable: Undecodable,
) -> Result<PartialListing<T>> {
    let mut items = Vec::with_capacity(names.len());
    let mut unreadable = 0;
    let mut reads = stream::iter(names)
        .map(|name| async move {
            let read = collection.get::<T>(backend, cipher, &name).await;
            (name, read)
        })
        .buffer_unordered(READ_CONCURRENCY);
    while let Some((name, read)) = reads.next().await {
        match read {
            Ok((item, _etag)) => items.extend(item),
            Err(e) if undecodable == Undecodable::Skip && is_undecodable(&e) => {
                tracing::warn!(target: "gitquarry_tracker::storage", repo = %uid, record = %format!("{what} {name}"), error = %format!("{e:#}"), "a record can't be parsed; left out of a listing");
                unreadable += 1;
            }
            Err(e) => return Err(e.context(format!("reading {what} {name}"))),
        }
    }
    Ok(PartialListing { items, unreadable })
}
