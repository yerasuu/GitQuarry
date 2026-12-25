//! Reading every record of a collection for a listing.

use super::READ_CONCURRENCY;
use anyhow::Result;
use futures::stream::{self, StreamExt};
use gitquarry_wire::without_contents;
use gitquarry_wire::{PartialListing, Uid};
use s3db::{Backend, Collection};
use s3db_crypto::Cipher;
use serde::de::DeserializeOwned;

/// What [`read_entries`] does with a record [`is_undecodable`] is about.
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
pub(crate) fn is_undecodable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<rmp_serde::decode::Error>())
}

/// What [`read_entries`] found, in the order of the names it was given.
pub(super) struct Entries<T> {
    /// Each with its name and its etag.
    pub(super) items: Vec<(String, T, Option<String>)>,
    /// The names left out under [`Undecodable::Skip`].
    pub(super) undecodable: Vec<String>,
}

/// The records `names` of `uid`'s `collection`; `what` names one in logs and
/// errors. One deleted since it was listed is left out uncounted.
///
/// # Errors
///
/// The first record that can't be read or decrypted, or, under
/// [`Undecodable::Fail`], parsed.
pub(super) async fn read_entries<T: DeserializeOwned + Default>(
    collection: &Collection,
    names: Vec<String>,
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    what: &str,
    undecodable: Undecodable,
) -> Result<Entries<T>> {
    let mut found = Entries {
        items: Vec::with_capacity(names.len()),
        undecodable: Vec::new(),
    };
    let mut reads = stream::iter(names)
        .map(|name| async move {
            let read = collection.get::<T>(backend, cipher, &name).await;
            (name, read)
        })
        .buffered(READ_CONCURRENCY);
    while let Some((name, read)) = reads.next().await {
        match read {
            Ok((Some(item), etag)) => found.items.push((name, item, etag)),
            Ok((None, _)) => {}
            Err(e) if undecodable == Undecodable::Skip && is_undecodable(&e) => {
                tracing::warn!(target: "gitquarry_tracker::storage", repo = %uid, record = %format!("{what} {name}"), error = %without_contents(&e), "a record can't be parsed; left out of a listing");
                found.undecodable.push(name);
            }
            Err(e) => return Err(e.context(format!("reading {what} {name}"))),
        }
    }
    Ok(found)
}

/// [`read_entries`] for a listing that needs neither names nor etags.
pub(super) async fn read_all<T: DeserializeOwned + Default>(
    collection: &Collection,
    names: Vec<String>,
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    what: &str,
    undecodable: Undecodable,
) -> Result<PartialListing<T>> {
    let found = read_entries(collection, names, backend, cipher, uid, what, undecodable).await?;
    Ok(PartialListing {
        items: found.items.into_iter().map(|(_name, item, _etag)| item).collect(),
        unreadable: found.undecodable.len(),
    })
}
