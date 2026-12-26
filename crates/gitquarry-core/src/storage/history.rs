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
/// entry of `collection`.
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
/// (deleted, then created anew) is left until that name is deleted again.
///
/// # Errors
///
/// A bucket error, a delete the bucket refused, or archived copies still
/// listed after the purge, such as one a concurrent deletion added.
pub async fn forget_deleted_history(backend: &dyn Backend, collection: &Collection) -> Result<()> {
    forget_deleted_history_except(backend, collection, BTreeSet::new()).await
}

/// [`forget_deleted_history`], leaving the copies of the names in `kept`, which
/// are no error either.
///
/// # Errors
///
/// As [`forget_deleted_history`].
pub async fn forget_deleted_history_except(
    backend: &dyn Backend,
    collection: &Collection,
    kept: BTreeSet<String>,
) -> Result<()> {
    let mut live = kept;
    live.extend(collection.list_names(backend).await?);
    for name in &deleted_with_history(backend, collection, &live).await? {
        for version in collection.list_versions(backend, name).await? {
            collection.forget_history_version(backend, name, &version).await?;
        }
    }
    let left = deleted_with_history(backend, collection, &live).await?;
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

/// Counts the archived copies [`forget_deleted_history`] would forget, one
/// per version of every name that is no longer a live entry of
/// `collection`, and changes nothing. Reads keys only, never a copy, so it
/// needs no cipher and reveals nothing of what the copies hold.
///
/// # Errors
///
/// A bucket error while listing the collection or its `.history/`.
pub async fn count_deleted_history(backend: &dyn Backend, collection: &Collection) -> Result<usize> {
    let live = collection.list_names(backend).await?.into_iter().collect();
    let mut copies = 0;
    for name in &deleted_with_history(backend, collection, &live).await? {
        copies += collection.list_versions(backend, name).await?.len();
    }
    Ok(copies)
}

/// The deleted names whose archived copies [`forget_deleted_history`] would
/// forget: for a caller that has to name what a failed purge left behind,
/// since a deleted entry is in no other listing. Reads keys only.
///
/// # Errors
///
/// A bucket error while listing the collection or its `.history/`.
pub async fn names_with_deleted_history(backend: &dyn Backend, collection: &Collection) -> Result<BTreeSet<String>> {
    let live = collection.list_names(backend).await?.into_iter().collect();
    deleted_with_history(backend, collection, &live).await
}

/// The names under `.history/` that aren't in `live`. A name is everything
/// before the last `/`: the version file after it is a single segment (s3db
/// validates the etag as one), while a name may itself contain `/`.
async fn deleted_with_history(
    backend: &dyn Backend,
    collection: &Collection,
    live: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    let history = format!("{}/.history/", collection.prefix);
    Ok(list_all_keys(backend, &history)
        .await?
        .iter()
        .filter_map(|key| key.strip_prefix(&history)?.rsplit_once('/').map(|(name, _)| name))
        .filter(|name| !live.contains(*name))
        .map(str::to_string)
        .collect())
}
