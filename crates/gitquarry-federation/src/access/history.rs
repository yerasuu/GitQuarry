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

/// The name of an entry and one of its archived versions, as
/// [`Collection::forget_history_version`] takes them.
pub(crate) type ArchivedVersion = (String, String);

/// What `.history/` holds of the names that are no longer a live entry.
#[derive(Debug, Default)]
pub(crate) struct DeletedHistory {
    /// The sealed copies.
    pub(crate) copies: BTreeSet<ArchivedVersion>,
    /// The versions with only the record of when they were archived left, which
    /// a purge that failed halfway or raced another deletion leaves behind.
    pub(crate) lone_times: BTreeSet<ArchivedVersion>,
}

/// Lists what [`forget_deleted_history`] would forget, and changes nothing.
/// Reads keys only, never a copy, so it needs no cipher and reveals nothing of
/// what the copies hold.
///
/// # Errors
///
/// A bucket error while listing the collection or its `.history/`.
pub(crate) async fn deleted_history(backend: &dyn Backend, collection: &Collection) -> Result<DeletedHistory> {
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
