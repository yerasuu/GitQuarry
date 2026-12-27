//! Purging what s3db archives on delete. `Collection::delete` keeps a sealed
//! copy of the removed entry under `<prefix>/.history/<name>/<etag>.json`
//! (plus a `.meta.json` timestamp), outside anything a caller deleting by
//! name or by prefix would reach. For an entity holding a credential that
//! copy is the credential at rest, after the user deleted it.

use super::{Backend, list_all_keys};
use anyhow::{Result, bail};
use s3db::Collection;
use std::collections::BTreeSet;

/// Forgets the archived versions of every name that is no longer a live
/// entry of `collection`, and the records of when they were archived.
///
/// The caller must only use this on a collection built `without_history`, as
/// all of gitquarry's are: then everything under `.history/` is a copy of a deleted entry, and nothing relies on it
/// (`Collection::restore` can't bring the entry back afterwards).
///
/// Sweeps every deleted name rather than only the one just deleted, so a
/// purge that failed before, or a deletion made before the caller purged at
/// all, is cleaned by the next deletion in the collection: a second delete
/// of an entry already gone is usually a no-op or a 404, so that entry's
/// own deletion can't be retried. The history of a name that is live again
/// (deleted, then created anew) is left to [`forget_history_of`].
///
/// # Errors
///
/// A bucket error, a delete the bucket refused, or archived copies still
/// listed after the purge, such as one a concurrent deletion added. A record of
/// a time that stays without its copy is none: it holds nothing of the entry.
pub async fn forget_deleted_history(backend: &dyn Backend, collection: &Collection) -> Result<()> {
    collection.forget_deleted_history(backend).await?;
    let left = collection.list_deleted_names(backend).await?;
    if !left.is_empty() {
        bail!(
            "archived copies of {} deleted entr(y/ies) are still under {}/.history/; \
             the next deletion in this collection retries the purge",
            left.len(),
            collection.prefix
        );
    }
    Ok(())
}

/// Forgets every archived version of `name`, a live entry or not, with the same
/// contract as [`forget_deleted_history`], which leaves those of a name that is
/// live again: here they are all copies of what was deleted under it before.
///
/// # Errors
///
/// A bucket error or a delete it refused: some of the copies may be left.
pub async fn forget_history_of(backend: &dyn Backend, collection: &Collection, name: &str) -> Result<()> {
    for version in collection.list_versions(backend, name).await? {
        collection.forget_history_version(backend, name, &version).await?;
    }
    Ok(())
}

/// The name of an entry and one of its archived versions, as
/// [`Collection::forget_history_version`] takes them.
pub type ArchivedVersion = (String, String);

/// What `.history/` holds of the names that are no longer a live entry.
#[derive(Debug, Default)]
pub struct DeletedHistory {
    /// The sealed copies.
    pub copies: BTreeSet<ArchivedVersion>,
    /// The versions with only the record of when they were archived left, which
    /// a purge that failed halfway or raced another deletion leaves behind.
    pub lone_times: BTreeSet<ArchivedVersion>,
}

/// Lists what [`forget_deleted_history`] would forget, and changes nothing.
/// Reads keys only, never a copy, so it needs no cipher and reveals nothing of
/// what the copies hold.
///
/// # Errors
///
/// A bucket error while listing the collection or its `.history/`.
pub async fn deleted_history(backend: &dyn Backend, collection: &Collection) -> Result<DeletedHistory> {
    let root = format!("{}/.history/", collection.prefix);
    let mut found = DeletedHistory::default();
    for key in list_all_keys(backend, &root).await? {
        let Some((name, file)) = key.strip_prefix(&root).and_then(|rest| rest.rsplit_once('/')) else {
            continue;
        };
        // Not a key s3db wrote, and it would refuse to forget it.
        if collection.key(name).is_err() {
            continue;
        }
        // s3db uses the second on a store that refuses a key as long as the first.
        let dated = file.strip_suffix(".meta.json").or_else(|| file.strip_suffix(".time"));
        if let Some(version) = dated {
            found.lone_times.insert((name.to_string(), version.to_string()));
        } else if let Some(version) = file.strip_suffix(".json") {
            found.copies.insert((name.to_string(), version.to_string()));
        }
    }
    if found.copies.is_empty() && found.lone_times.is_empty() {
        return Ok(found);
    }
    // Listed last: a deletion archives its copy while the entry is still live.
    let live: BTreeSet<String> = collection.list_names(backend).await?.into_iter().collect();
    found.copies.retain(|(name, _)| !live.contains(name));
    let DeletedHistory { copies, lone_times } = &mut found;
    lone_times.retain(|time| !live.contains(&time.0) && !copies.contains(time));
    Ok(found)
}
