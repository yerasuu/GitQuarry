//! Fetching, in one `git fetch`, the objects the plan needs to read.

use super::mirror::check_object_formats;
use super::redacted;
use crate::access::{self};
use anyhow::Result;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use std::collections::BTreeSet;
use std::path::Path;

/// Most refs one run fetches objects for. Whoever can push to the remote can
/// create refs by the thousand; the rest wait for the next run, which finds
/// the ones fetched now already here.
pub(super) const MAX_FETCH_REFS_PER_SWEEP: usize = 256;

/// Bytes one run's fetch may write. git has no client-side cap on what a
/// fetch takes in (see `git_remote::fetch_untrusted`), and a pull mirror's
/// remote is whoever can push to it. A first pull of a history larger than
/// this never completes; that history comes in by a push instead.
const MAX_SWEEP_FETCH_BYTES: u64 = 2 << 30;

/// Whether [`plan_ref_sync`](super::plan::plan_ref_sync) reads the remote's objects for this ref: the two
/// sides differ and both exist (ancestry, or a tag's target), or only the
/// remote has it and this mirror pulls it. A ref present on one side only
/// with a `last_synced` sha was deleted, which the planner never acts on
/// here.
pub(super) fn needs_remote_objects(
    local: Option<&str>,
    remote: Option<&str>,
    last_synced: Option<&str>,
    direction: access::SyncDirection,
) -> bool {
    let deleted_one_side = last_synced.is_some() && (local.is_none() || remote.is_none());
    !deleted_one_side && remote.is_some() && local != remote && (local.is_some() || direction.allows_pull())
}

/// What [`prefetch_remote_objects`] brought, waiting to be moved into the
/// served mirror once its exclusive lock is held.
#[derive(Default)]
pub(super) struct Prefetch {
    /// The scratch dir inside the served mirror and the bare repo in it
    /// that holds the fetched objects.
    fetched: Option<(tempfile::TempDir, std::path::PathBuf)>,
    /// Why nothing was fetched, already without the token.
    error: Option<String>,
    /// Refs past [`MAX_FETCH_REFS_PER_SWEEP`], left for the next run.
    pub(super) deferred: BTreeSet<String>,
}

impl Prefetch {
    /// Moves the fetched objects into `bare_repo` and returns why some ref's
    /// objects may still be missing, if anything went wrong.
    pub(super) async fn adopt_into(&self, bare_repo: &Path) -> Option<String> {
        let Some((_scratch, dir)) = &self.fetched else {
            return self.error.clone();
        };
        crate::git_remote::adopt_objects(dir, bare_repo)
            .await
            .err()
            .map(|e| format!("couldn't move the fetched objects into the repo: {e:#}"))
    }
}

/// Fetches, in one `git fetch`, the objects of every ref this run's plan
/// will read and the served mirror lacks, for a mirror that can pull.
///
/// The fetch goes into a bare repo of its own inside the served mirror,
/// borrowing the mirror's objects through alternates, while the repo's lock
/// is held shared: clones and other reads carry on during the download, and
/// nothing reaches the served mirror until [`Prefetch::adopt_into`] moves it
/// there under the exclusive lock. Through `git_remote::fetch_untrusted`, so
/// bounded by [`MAX_SWEEP_FETCH_BYTES`] and `GIT_OP_TIMEOUT` as a whole,
/// fsck'd, with no hooks and only the URL's own transport.
///
/// A mirror that can't pull fetches nothing: see the ref loop of
/// [`sync_mirror_once`](super::sync_mirror_once) for what it does with a remote sha it lacks.
///
/// `default_branch` is fetched before any other ref, so that the cap never
/// leaves it for a run after the one that chooses the repo's `HEAD`.
///
/// `first_deleting_run`: refs missing here are about to be forgotten, so they
/// are fetched as new ones.
///
/// # Errors
///
/// The two sides' object formats differ ([`check_object_formats`]), or the
/// served mirror can't be opened or read. A failed or oversized fetch is not
/// an error here: it is reported per ref.
pub(super) async fn prefetch_remote_objects(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    remote_refs: &std::collections::HashMap<String, String>,
    default_branch: Option<&str>,
    first_deleting_run: bool,
) -> Result<Prefetch> {
    let served = ctx.open_mirror_read(resolved).await?;
    let format = gitquarry_core::git::object_format(&served.path).await?;
    check_object_formats(format, remote_refs, mirror.provider)?;
    if !mirror.direction.allows_pull() {
        return Ok(Prefetch::default());
    }
    let local_refs = crate::git_remote::list_refs_with_sha(&served.path).await?;
    let mut wanted: Vec<(&String, &String)> = remote_refs
        .iter()
        .filter(|(name, sha)| {
            let local = local_refs.get(*name).map(String::as_str);
            let last_synced = mirror.last_synced.get(*name).map(String::as_str);
            crate::deletion::in_scope(mirror, name)
                && crate::validate::validate_mirror_ref_name(name).is_ok()
                && needs_remote_objects(
                    local,
                    Some(sha),
                    last_synced.filter(|_| local.is_some() || !first_deleting_run),
                    mirror.direction,
                )
        })
        .collect();
    let missing =
        gitquarry_core::git::missing_objects(&served.path, wanted.iter().map(|(_, sha)| sha.as_str())).await?;
    wanted.retain(|(_, sha)| missing.contains(*sha));
    wanted.sort_by_key(|&(name, _)| (default_branch != Some(name.as_str()), name));
    let mut prefetch = Prefetch {
        deferred: wanted
            .iter()
            .skip(MAX_FETCH_REFS_PER_SWEEP)
            .map(|(name, _)| (*name).clone())
            .collect(),
        ..Prefetch::default()
    };
    if wanted.is_empty() {
        return Ok(prefetch);
    }
    let refspecs: Vec<String> = wanted
        .iter()
        .take(MAX_FETCH_REFS_PER_SWEEP)
        .map(|(name, _)| format!("+{name}:{name}"))
        .collect();
    let scratch = gitquarry_core::git::scratch_dir(&served.path)?;
    let dir = scratch.path().join("fetch.git");
    crate::divergence::init_workspace(&dir, &served.path, format.as_str()).await?;
    match crate::git_remote::fetch_untrusted(
        &dir,
        &mirror.remote_url,
        mirror.token.expose(),
        &refspecs,
        MAX_SWEEP_FETCH_BYTES,
        ctx.mirror_pack_memory,
    )
    .await
    {
        Ok(crate::git_remote::Fetched::Done) => prefetch.fetched = Some((scratch, dir)),
        Ok(crate::git_remote::Fetched::OverBudget) => {
            prefetch.error = Some(format!(
                "the remote's new objects exceed {MAX_SWEEP_FETCH_BYTES} bytes; nothing was fetched"
            ));
        }
        Err(e) => prefetch.error = Some(redacted(&e, mirror)),
    }
    Ok(prefetch)
}
