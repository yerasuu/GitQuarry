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
use gitquarry_core::storage::remote::Manifest;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use tracing::info;

/// What the served mirror has and the bucket doesn't, as `(ref, sha)`, and the
/// refs the bucket has by now.
type Found = (HashMap<String, String>, BTreeMap<String, String>);

/// What [`take_back_unsaved_refs`] did for the mirror being synced.
#[derive(Default)]
pub(crate) struct Unsaved {
    /// The mirror with its `last_synced` corrected, when anything was unsaved.
    pub(crate) corrected: Option<ExternalMirror>,
    /// Unsaved refs still in the served mirror. The bucket doesn't have them,
    /// so this run must neither push nor record them: the next manifest change
    /// drops them from the served mirror, and a `last_synced` written now
    /// would then read as a deletion here.
    pub(crate) left: BTreeSet<String>,
}

/// Puts such refs back at what the manifest holds, so this run compares and
/// pulls them like any other, with the repo's policy applied. Only the ones
/// `mirror` pulls again without losing a commit: its remote is at the same sha
/// or, for a branch, ahead of it. The rest stay as they are
/// ([`Unsaved::left`]), since the served mirror may be the one place that has
/// their commits. Any manifest write drops them from it, so they are kept as
/// records first (`crate::deletion::keep_unsaved`), except the ones
/// [`needs_record`] leaves out.
///
/// The `last_synced` of every mirror of the repo is corrected first, for every
/// unsaved ref and whatever `mirror` tracks: any manifest write drops the ref
/// from the served mirror, and one missing here with a `last_synced` reads as
/// deleted here, which the next run of its own mirror would do on the forge.
///
/// The caller holds the repo's exclusive lock on `bare_repo`, which it opened
/// at `synced_to`, and already brought the remote's objects there.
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
    synced_to: &Manifest,
    remote_refs: &HashMap<String, String>,
) -> Result<Unsaved> {
    let Some((unsaved, saved)) = find(resolved, bare_repo, synced_to).await? else {
        return Ok(Unsaved::default());
    };
    let mirrors = crate::domain::list(ctx, &resolved.uid).await?;
    correct_last_synced(ctx, resolved, &mirrors, &unsaved, synced_to).await?;
    let mut corrected = mirror.clone();
    for (name, sha) in corrections(&mirror.last_synced, &unsaved, &synced_to.refs) {
        match sha {
            Some(sha) => corrected.last_synced.insert(name.to_string(), sha.to_string()),
            None => corrected.last_synced.remove(name),
        };
    }

    let pullable = pulled_again(mirror, bare_repo, &unsaved, &saved, remote_refs).await?;
    let mut lost = Vec::new();
    for (name, sha) in unsaved.iter().filter(|(name, _)| !pullable.contains(*name)) {
        if needs_record(bare_repo, name, sha, saved.get(name)).await? {
            lost.push((name.clone(), sha.clone()));
        }
    }
    crate::deletion::keep_unsaved(ctx, resolved, mirror, bare_repo, &lost).await?;
    let left: BTreeSet<String> = unsaved.into_keys().filter(|name| !pullable.contains(name)).collect();
    info!(repo = %resolved.uid, mirror = %mirror.id, pulled_again = pullable.len(), left = left.len(), "refs pulled earlier were never stored");

    // Deletions first: a ref in the manifest may need the path of one that
    // isn't (`a` and `a/b`).
    let (moved, created): (Vec<_>, Vec<_>) = pullable.iter().partition(|name| saved.contains_key(*name));
    for name in created {
        gitquarry_core::git::delete_ref(bare_repo, name).await?;
    }
    for name in moved {
        gitquarry_core::git::update_ref(bare_repo, name, &saved[name]).await?;
    }
    Ok(Unsaved {
        corrected: Some(corrected),
        left,
    })
}

/// Keeps such refs before someone else than a sync writes to the repo: the write
/// drops them from the served mirror, and what is left then can't be told from a
/// ref deleted here. The `last_synced` of every mirror is corrected as
/// [`take_back_unsaved_refs`] does, so the next sync takes them as new, and
/// their commits are kept as records.
///
/// Also the ones a sync would pull again: only the forge can tell which those
/// are, and a write to this repo doesn't wait for one.
///
/// The caller holds the repo's exclusive lock on `bare_repo`, which it opened
/// at `synced_to`.
///
/// # Errors
///
/// The bucket or the served mirror can't be read or written. A single ref whose
/// commits can't be kept is only logged.
pub async fn keep_unsaved_refs(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    bare_repo: &Path,
    synced_to: &Manifest,
) -> Result<()> {
    let Some((unsaved, saved)) = find(resolved, bare_repo, synced_to).await? else {
        return Ok(());
    };
    let mirrors = crate::domain::list(ctx, &resolved.uid).await?;
    // Whichever pulled each one, as far as can be told: its retention applies.
    let owner = |name: &str, sha: &String| {
        mirrors
            .iter()
            .position(|m| m.last_synced.get(name) == Some(sha))
            .or_else(|| mirrors.iter().position(|m| crate::deletion::in_scope(m, name)))
    };
    let mut lost: BTreeMap<usize, Vec<(String, String)>> = BTreeMap::new();
    for (name, sha) in &unsaved {
        if let Some(owner) = owner(name, sha)
            && needs_record(bare_repo, name, sha, saved.get(name)).await?
        {
            lost.entry(owner).or_default().push((name.clone(), sha.clone()));
        }
    }
    correct_last_synced(ctx, resolved, &mirrors, &unsaved, synced_to).await?;
    for (owner, lost) in lost {
        crate::deletion::keep_unsaved(ctx, resolved, &mirrors[owner], bare_repo, &lost).await?;
    }
    Ok(())
}

/// `None` when the bucket has all that the served mirror has.
async fn find(resolved: &ResolvedRepo, bare_repo: &Path, synced_to: &Manifest) -> Result<Option<Found>> {
    let mut unsaved = crate::git_remote::list_refs_with_sha(bare_repo).await?;
    // Behind the manifest, not ahead of it: git doesn't let the served mirror
    // follow it there, so putting one back would fail this run and every later
    // one.
    for refused in gitquarry_core::mirror::refused_refs(bare_repo).await? {
        unsaved.remove(&refused.name);
    }
    unsaved.retain(|name, sha| synced_to.refs.get(name) != Some(sha));
    if unsaved.is_empty() {
        return Ok(None);
    }
    // A push is stored by the hook's process, which this one's cache doesn't
    // see until it expires: the refs it moved are ahead of the manifest read
    // above and saved all the same.
    let saved = resolved.remote.get_manifest_uncached().await?.refs;
    unsaved.retain(|name, sha| saved.get(name) != Some(sha));
    Ok((!unsaved.is_empty()).then_some((unsaved, saved)))
}

async fn correct_last_synced(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirrors: &[ExternalMirror],
    unsaved: &HashMap<String, String>,
    synced_to: &Manifest,
) -> Result<()> {
    for mirror in mirrors {
        let mut changes = RefChanges::default();
        for (name, sha) in corrections(&mirror.last_synced, unsaved, &synced_to.refs) {
            changes.last_synced(name, sha);
        }
        changes
            .write(ctx, &resolved.uid, &mirror.id)
            .await
            .with_context(|| format!("correcting what mirror {} last synced", mirror.id))?;
    }
    Ok(())
}

/// What `last_synced` must say of each unsaved ref it is wrong about, `None`
/// for nothing. Any sha is wrong for a ref the bucket didn't have; for one it
/// had, only the unsaved sha is, an older one being a sha both sides did hold.
/// `synced_to` is what the served mirror was opened at, not what the bucket has
/// by now: a sha another host stored since was never on the other side.
fn corrections<'a>(
    last_synced: &'a BTreeMap<String, String>,
    unsaved: &'a HashMap<String, String>,
    synced_to: &'a BTreeMap<String, String>,
) -> impl Iterator<Item = (&'a str, Option<&'a str>)> {
    unsaved.iter().filter_map(|(name, sha)| {
        let synced = last_synced.get(name)?;
        let held = synced_to.get(name).map(String::as_str);
        (held.is_none() || synced == sha).then_some((name.as_str(), held))
    })
}

/// Whether an unsaved ref that isn't pulled again has to be kept as a record.
/// Not a branch that the bucket has further ahead: nothing of it is lost.
async fn needs_record(bare_repo: &Path, name: &str, sha: &str, saved: Option<&String>) -> Result<bool> {
    let Some(saved) = saved else {
        return Ok(true);
    };
    // Another host may have stored `saved` since, with no object of it here.
    if !name.starts_with("refs/heads/")
        || !gitquarry_core::git::missing_objects(bare_repo, [saved.as_str()])
            .await?
            .is_empty()
    {
        return Ok(true);
    }
    Ok(!gitquarry_core::git::is_ancestor(bare_repo, sha, saved).await?)
}

/// The unsaved refs `mirror` can take back. A tag only at the very object its
/// remote has: ancestry doesn't order tags (`engine::plan_ref_sync`), and a
/// tag object left behind is lost even when its commit isn't.
async fn pulled_again(
    mirror: &ExternalMirror,
    bare_repo: &Path,
    unsaved: &HashMap<String, String>,
    saved: &BTreeMap<String, String>,
    remote_refs: &HashMap<String, String>,
) -> Result<BTreeSet<String>> {
    let mut pullable = BTreeSet::new();
    if !mirror.direction.allows_pull() {
        return Ok(pullable);
    }
    let candidates: Vec<(&String, &String, &String)> = unsaved
        .iter()
        .filter(|(name, _)| crate::deletion::in_scope(mirror, name))
        .filter_map(|(name, sha)| Some((name, sha, remote_refs.get(name)?)))
        .collect();
    // Collected: the lazy iterator, held across the await, leaves the sync's
    // future without the `Send` its callers' handlers need.
    let needed: Vec<&str> = candidates
        .iter()
        .flat_map(|(name, _, remote)| std::iter::once(*remote).chain(saved.get(*name)))
        .map(String::as_str)
        .collect();
    let missing = gitquarry_core::git::missing_objects(bare_repo, needed).await?;
    for (name, sha, remote) in candidates {
        if missing.contains(remote) || saved.get(name).is_some_and(|sha| missing.contains(sha)) {
            continue;
        }
        if sha == remote
            || (name.starts_with("refs/heads/") && gitquarry_core::git::is_ancestor(bare_repo, sha, remote).await?)
        {
            pullable.insert(name.clone());
        }
    }
    Ok(pullable)
}
