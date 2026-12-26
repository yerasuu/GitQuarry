//! Purging what s3db archives on delete: `Collection::delete` keeps a sealed
//! copy of the removed entry under `<prefix>/.history/<name>/`, so deleting
//! a credential would otherwise leave it in the bucket. Same contract as
//! `gitquarry_core::storage::history`, which this binary can't depend on:
//! it talks to core only over loopback HTTP.

use anyhow::{Result, bail};
use s3db::{Backend, Collection, list_all_keys};
use std::collections::BTreeSet;

/// Forgets the archived versions of every name that is no longer a live
/// entry of `collection`. Only for a collection built `without_history`, so
/// that everything under `.history/` is a copy of a deleted entry.
///
/// Sweeps every deleted name, not only the one just deleted, so a purge
/// that failed before, or a deletion made before this purge existed, is
/// cleaned by the next deletion in the collection.
///
/// # Errors
///
/// A bucket error, a delete the bucket refused, or archived copies still
/// listed after the purge, such as one a concurrent deletion added.
pub(crate) async fn forget_deleted_history(backend: &dyn Backend, collection: &Collection) -> Result<()> {
    forget_deleted_history_except(backend, collection, BTreeSet::new()).await
}

/// [`forget_deleted_history`], leaving the copies of the names in `kept`, which
/// are no error either.
///
/// # Errors
///
/// As [`forget_deleted_history`].
pub(crate) async fn forget_deleted_history_except(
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

/// The deleted names whose archived copies [`forget_deleted_history`] would
/// forget.
///
/// # Errors
///
/// A bucket error while listing the collection or its `.history/`.
pub(crate) async fn names_with_deleted_history(
    backend: &dyn Backend,
    collection: &Collection,
) -> Result<BTreeSet<String>> {
    let live = collection.list_names(backend).await?.into_iter().collect();
    deleted_with_history(backend, collection, &live).await
}

/// The names under `.history/` that aren't in `live`: everything before the
/// last `/`, since s3db validates the version after it as one segment.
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
