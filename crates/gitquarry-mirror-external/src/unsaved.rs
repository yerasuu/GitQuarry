//! Refs a sync moved in the served mirror and never got into the bucket.
//!
//! Versions that moved the served mirror before the manifest left them behind
//! whenever the manifest write failed, and the next run then recorded them as
//! in sync. `AppContext::open_mirror` doesn't correct them while the manifest
//! stays as it was, and both sides look equal, so no run ever stored them.

use crate::access::ExternalMirror;
use crate::ref_state::RefChanges;
use anyhow::{Context, Result};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use tracing::info;

/// Puts such refs back at what the manifest holds, so this run compares and
/// pulls them like any other, with the repo's policy applied. Only the ones
/// `mirror` can pull again; the rest are left as they are, since the served
/// mirror may be the one place that has their commits.
///
/// Returns `mirror` with its `last_synced` corrected when it named one of those
/// shas. That is stored first, for every mirror of the repo: a ref missing here
/// with a `last_synced` reads as deleted here, and a run that stopped halfway
/// would have the next one delete it on the forge.
///
/// The caller holds the repo's exclusive lock on `bare_repo`.
///
/// # Errors
///
/// The bucket or the served mirror can't be read or written. The refs are
/// found again by the next run.
pub(crate) async fn take_back_unsaved_refs(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    bare_repo: &Path,
    remote_refs: &HashMap<String, String>,
) -> Result<Option<ExternalMirror>> {
    if !mirror.direction.allows_pull() {
        return Ok(None);
    }
    // In this order: a manifest another host replaces in between makes the
    // served mirror out of date, not ahead.
    let (manifest, _etag) = resolved.remote.get_manifest().await?;
    if !gitquarry_core::mirror::is_synced(&resolved.remote, bare_repo).await? {
        return Ok(None);
    }
    let mut unsaved = crate::git_remote::list_refs_with_sha(bare_repo).await?;
    unsaved.retain(|name, sha| {
        manifest.refs.get(name) != Some(sha)
            && remote_refs.contains_key(name)
            && crate::deletion::in_scope(mirror, name)
    });
    if unsaved.is_empty() {
        return Ok(None);
    }
    info!(repo = %resolved.uid, mirror = %mirror.id, refs = unsaved.len(), "refs pulled earlier were never stored, pulling them again");

    let wrongly_synced = |last_synced: &BTreeMap<String, String>| -> Vec<String> {
        unsaved
            .iter()
            .filter(|(name, sha)| last_synced.get(*name) == Some(sha))
            .map(|(name, _)| name.clone())
            .collect()
    };
    for other in crate::domain::list(ctx, &resolved.uid).await? {
        let mut changes = RefChanges::default();
        for name in wrongly_synced(&other.last_synced) {
            changes.last_synced(&name, manifest.refs.get(&name).map(String::as_str));
        }
        changes
            .write(ctx, &resolved.uid, &other.id)
            .await
            .with_context(|| format!("correcting what mirror {} last synced", other.id))?;
    }
    let mut corrected = mirror.clone();
    for name in wrongly_synced(&mirror.last_synced) {
        match manifest.refs.get(&name) {
            Some(sha) => corrected.last_synced.insert(name, sha.clone()),
            None => corrected.last_synced.remove(&name),
        };
    }

    // Deletions first: a ref in the manifest may need the path of one that
    // isn't (`a` and `a/b`).
    let (moved, created): (Vec<_>, Vec<_>) = unsaved.keys().partition(|name| manifest.refs.contains_key(*name));
    for name in created {
        gitquarry_core::git::delete_ref(bare_repo, name).await?;
    }
    for name in moved {
        gitquarry_core::git::update_ref(bare_repo, name, &manifest.refs[name]).await?;
    }
    Ok(Some(corrected))
}
