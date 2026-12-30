//! Writing the refs a sync took from a remote into the bucket: one pack and
//! one manifest compare-and-swap however many refs there are. The manifest is
//! one object holding every ref of the repo, so a write per ref would upload
//! it, growing, once for each.

use crate::access::ExternalMirror;
use crate::archived::MirrorWrites;
use crate::ref_state::encoded_len;
use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::events::{self, RepoEvent};
use gitquarry_core::mirror::policy::refuses_update;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_core::storage::remote::Manifest;
use gitquarry_wire::without_contents;
use s3db::payload::MAX_OBJECT_BYTES;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tracing::warn;

/// How many times a manifest compare-and-swap is attempted before giving up,
/// the bound `storage::merge_requests::next_mr_number` uses for its own loop.
pub(crate) const MANIFEST_CAS_MAX_RETRIES: u32 = 8;

/// A ref to move in the manifest.
pub(crate) struct PulledRef {
    pub(crate) ref_name: String,
    pub(crate) sha: String,
    /// What the ref held when the move was decided, `None` for a ref that
    /// didn't exist. The move only happens while the manifest still agrees:
    /// what landed since was never compared with `sha`.
    pub(crate) expected: Option<String>,
    /// Not to be moved if it is the branch `HEAD` points at by then.
    pub(crate) unless_head: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Persisted {
    Written,
    /// Another writer had put the ref at the same sha before this one tried.
    AlreadyThere,
}

type Outcome = Result<Persisted, String>;

/// Moves every ref of `pulled` in the manifest, in one write, after uploading
/// one pack with what the bucket lacks of them. Returns one outcome per ref,
/// in the order of `pulled`.
///
/// The bucket is the source of truth: a ref moved only in the served mirror
/// is undone by the next `AppContext::open_mirror`. The caller must hold the
/// objects of every sha in `git_dir` and have applied the repo's own policy.
/// Whether the repo is archived, the ref protected and `mirror` still as the run
/// read it is asked again right before the write, since fetching and uploading
/// may have taken minutes.
///
/// A ref that can't be written alone is left out and the rest still land: one
/// that no longer holds its `expected`, one whose name can't coexist with
/// another ref, one whose history is incomplete in `git_dir`, a new one the
/// manifest has no room for. A failure of
/// the upload or of the write itself fails every ref not settled by then, and
/// moves none of them. So does a purge of the repo, which leaves nothing of
/// this in the bucket.
///
/// A repo whose `HEAD` names no branch gets one: `default_branch`, if the repo
/// has it by then, or else the first branch of `pulled`.
pub(crate) async fn persist_pulled_refs(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    git_dir: &Path,
    pulled: &[PulledRef],
    default_branch: Option<&str>,
) -> Vec<Outcome> {
    let mut settled = vec![None; pulled.len()];
    let rest = match write_unsettled(
        MirrorWrites { ctx, resolved, mirror },
        git_dir,
        pulled,
        default_branch,
        &mut settled,
    )
    .await
    {
        Ok(()) => Ok(Persisted::Written),
        Err(e) => {
            warn!(repo = %resolved.uid, refs = pulled.len(), error = %without_contents(&e), "couldn't persist pulled refs");
            Err(e.to_string())
        }
    };
    settled
        .into_iter()
        .map(|outcome| outcome.unwrap_or_else(|| rest.clone()))
        .collect()
}

/// Leaves `None` in `settled` for the refs the returned result is about.
async fn write_unsettled(
    writes: MirrorWrites<'_>,
    git_dir: &Path,
    pulled: &[PulledRef],
    default_branch: Option<&str>,
    settled: &mut [Option<Outcome>],
) -> Result<()> {
    let MirrorWrites { ctx, resolved, .. } = writes;
    let mut tried = false;
    let mut uploaded = BTreeSet::new();
    for attempt in 1..=MANIFEST_CAS_MAX_RETRIES {
        let read = resolved.remote.get_manifest().await?;
        // Writing a manifest would bring a purged repo back without its config.
        // A repo that never got a ref may have none, but not once a write has
        // lost to another one.
        if read.1.is_none() && (resolved.remote.discard_if_purged(&uploaded).await? || tried) {
            bail!("the repo is gone, nothing was pulled");
        }
        let (mut manifest, etag) = refresh_if_moved(resolved, read, pulled, settled).await?;
        let mut have_tips: Vec<String> = manifest.refs.values().cloned().collect();
        for (pull, outcome) in pulled.iter().zip(settled.iter_mut()).filter(|(_, o)| o.is_none()) {
            *outcome = settle_against(&manifest.refs, pull);
            // The S3 client resends a request whose response was lost, so a
            // write that landed can still answer `Conflict`.
            if tried && *outcome == Some(Ok(Persisted::AlreadyThere)) {
                *outcome = Some(Ok(Persisted::Written));
            }
            if outcome.is_none() && pull.unless_head && manifest.head.as_ref() == Some(&pull.ref_name) {
                *outcome = Some(Err(format!(
                    "'{}' became this repo's default branch; not moved",
                    pull.ref_name
                )));
            }
            if outcome.is_none() {
                manifest.refs.insert(pull.ref_name.clone(), pull.sha.clone());
            }
        }
        settle_oversized(&mut manifest, pulled, default_branch, settled)?;
        let unsettled: Vec<&PulledRef> = pulled
            .iter()
            .zip(settled.iter())
            .filter_map(|(pull, outcome)| outcome.is_none().then_some(pull))
            .collect();
        if unsettled.is_empty() {
            return Ok(());
        }
        let default_branch = default_branch.filter(|name| manifest.refs.contains_key(*name));
        for ref_name in default_branch
            .into_iter()
            .chain(unsettled.iter().map(|pull| pull.ref_name.as_str()))
        {
            give_head(&mut manifest, ref_name);
        }

        // A tip another host pushed since this mirror was synced has no
        // object here, and git refuses to exclude what it can't find.
        // Leaving it out only makes the pack larger.
        let absent = gitquarry_core::git::missing_objects(git_dir, have_tips.iter().map(String::as_str)).await?;
        have_tips.retain(|tip| !absent.contains(tip));
        let scratch = gitquarry_core::git::scratch_dir(git_dir)?;
        let new_tips = unsettled.iter().map(|pull| pull.sha.as_str());
        let pack = match gitquarry_core::git::pack_objects_for_tips(
            git_dir,
            new_tips,
            &have_tips,
            scratch.path(),
            ctx.mirror_pack_memory,
        )
        .await
        {
            Ok(pack) => pack,
            Err(e) => {
                if !settle_incomplete(git_dir, pulled, settled).await? {
                    return Err(e);
                }
                // Everything incomplete was just settled, so this costs
                // one attempt, once.
                continue;
            }
        };
        let mut uploaded_bytes = 0;
        if let Some(pack) = pack {
            // Best-effort size read, same tolerance the pre-receive hook's
            // own accounting has.
            if let Ok(meta) = tokio::fs::metadata(&pack.pack_path).await {
                uploaded_bytes = meta.len();
            }
            // Before the manifest, always: a ref must never be readable
            // ahead of its objects.
            resolved
                .remote
                .upload_pack(&pack.base_name, &pack.pack_path, &pack.idx_path)
                .await?;
            uploaded.insert(pack.base_name);
        }
        let refused = match resolved.remote.get_repo_config_uncached().await {
            Ok(config) => settle_refused(&config, git_dir, pulled, settled).await,
            Err(e) => Err(e),
        };
        if !matches!(refused, Ok(false)) {
            // A purge marks the config deleted, then deletes it.
            if resolved.remote.discard_if_purged(&uploaded).await? {
                bail!("the repo is gone, nothing was pulled");
            }
            refused?;
            continue;
        }
        if let Err(refused) = writes.same_mirror().await {
            // Nothing will name the pack.
            resolved.remote.discard_if_purged(&uploaded).await?;
            return Err(refused.into());
        }
        match resolved.remote.put_manifest(&manifest, etag.as_deref()).await? {
            Cas::Ok => {
                // It also lands between a purge's listing, which missed the
                // pack, and its delete of the manifest.
                if resolved.remote.discard_if_purged(&uploaded).await? {
                    bail!("the repo is gone, nothing was pulled");
                }
                account(
                    ctx,
                    resolved,
                    git_dir,
                    &unsettled,
                    manifest.head.as_deref(),
                    uploaded_bytes,
                )
                .await;
                if !uploaded.is_empty() {
                    announce_packs(ctx, resolved);
                }
                return Ok(());
            }
            Cas::Conflict if attempt < MANIFEST_CAS_MAX_RETRIES => {
                tried = true;
                gitquarry_core::storage::cas_retry_backoff(attempt).await;
            }
            Cas::Conflict => break,
        }
    }
    bail!("too many CAS conflicts persisting pulled refs to S3 (giving up after {MANIFEST_CAS_MAX_RETRIES} attempts)")
}

/// For whoever has just stored a pack that no push brought.
pub(crate) fn announce_packs(ctx: &AppContext, resolved: &ResolvedRepo) {
    let repo_uid = resolved.uid.clone();
    events::emit(ctx, RepoEvent::PacksPulled { repo_uid });
}

/// `read`, or the bucket's manifest where `read` would fail a ref: the hook of a
/// push stores it from a process of its own, and this one's cache answers with
/// the manifest from before until it expires.
async fn refresh_if_moved(
    resolved: &ResolvedRepo,
    read: (Manifest, Option<String>),
    pulled: &[PulledRef],
    settled: &[Option<Outcome>],
) -> Result<(Manifest, Option<String>)> {
    let moved = pulled
        .iter()
        .zip(settled)
        .any(|(pull, outcome)| outcome.is_none() && matches!(settle_against(&read.0.refs, pull), Some(Err(_))));
    match moved {
        true => resolved.remote.reread_manifest().await,
        false => Ok(read),
    }
}

/// Points a `HEAD` that names no branch at `ref_name`, if that is one. Never at
/// a tag: a clone would check it out detached, and nothing moves `HEAD` off it
/// but the owner. Earlier versions did leave it on one.
pub(crate) fn give_head(manifest: &mut Manifest, ref_name: &str) {
    if is_branch(ref_name) && lacks_head(manifest) {
        manifest.head = Some(ref_name.to_string());
    }
}

/// Whether [`give_head`] would still choose this repo's `HEAD`.
pub(crate) fn lacks_head(manifest: &Manifest) -> bool {
    !manifest.head.as_deref().is_some_and(is_branch)
}

fn is_branch(ref_name: &str) -> bool {
    ref_name.starts_with("refs/heads/")
}

/// Takes back out of `manifest`, last first, the unsettled refs that are new to
/// it until it can be stored, and fails each. A ref that only moves takes no
/// more room than before. Done before the pack is built: one whose manifest is
/// then refused stays in the bucket with nothing naming it.
fn settle_oversized(
    manifest: &mut Manifest,
    pulled: &[PulledRef],
    default_branch: Option<&str>,
    settled: &mut [Option<Outcome>],
) -> Result<()> {
    // `HEAD` is given later, at most to one of these names.
    let longest = pulled
        .iter()
        .map(|pull| pull.ref_name.as_str())
        .chain(default_branch)
        .max_by_key(|name| name.len());
    let limit = MAX_OBJECT_BYTES - encoded_len(&longest)?;
    let mut size = encoded_len(manifest)?;
    for (pull, outcome) in pulled.iter().zip(settled).rev() {
        if size <= limit {
            break;
        }
        if outcome.is_some() || pull.expected.is_some() {
            continue;
        }
        manifest.refs.remove(&pull.ref_name);
        size -= encoded_len(&pull.ref_name)? + encoded_len(&pull.sha)?;
        *outcome = Some(Err(format!(
            "no room for '{}': this repo's list of refs is at its {MAX_OBJECT_BYTES}-byte limit",
            pull.ref_name
        )));
    }
    Ok(())
}

/// `None` when `pull` can be written over `refs`, its outcome otherwise.
fn settle_against(refs: &BTreeMap<String, String>, pull: &PulledRef) -> Option<Outcome> {
    let ref_name = &pull.ref_name;
    let current = refs.get(ref_name);
    if current == Some(&pull.sha) {
        return Some(Ok(Persisted::AlreadyThere));
    }
    if current != pull.expected.as_ref() {
        let read = pull.expected.as_deref().unwrap_or("absent");
        return Some(Err(format!(
            "'{ref_name}' changed in this repo since the sync read it at {read}; not moved"
        )));
    }
    nested_ref(refs, ref_name).map(|other| Err(format!("'{ref_name}' can't exist next to '{other}' in this repo")))
}

/// The ref of `refs` that can't exist next to `ref_name`: git keeps `a` and
/// `a/b` as a file and a directory of one name. With both in the manifest no
/// served mirror could be synced from it again.
pub(crate) fn nested_ref<'a>(refs: &'a BTreeMap<String, String>, ref_name: &str) -> Option<&'a str> {
    let children = format!("{ref_name}/");
    let child = refs
        .range(children.clone()..)
        .next()
        .map(|(name, _)| name.as_str())
        .filter(|name| name.starts_with(&children));
    let parent = || {
        ref_name
            .match_indices('/')
            .find_map(|(at, _)| refs.get_key_value(&ref_name[..at]))
            .map(|(name, _)| name.as_str())
    };
    child.or_else(parent)
}

/// Fails each unsettled ref whose history isn't whole in `git_dir`, which is
/// what makes one ref break the pack of all of them. `false` if there is none.
async fn settle_incomplete(git_dir: &Path, pulled: &[PulledRef], settled: &mut [Option<Outcome>]) -> Result<bool> {
    let mut found = false;
    for (pull, outcome) in pulled.iter().zip(settled).filter(|(_, o)| o.is_none()) {
        if !gitquarry_core::git::objects_complete(git_dir, &pull.sha).await? {
            *outcome = Some(Err(format!(
                "the history of '{}' at {} is incomplete here; not pulled",
                pull.ref_name, pull.sha
            )));
            found = true;
        }
    }
    Ok(found)
}

/// Fails each unsettled ref that the repo's `config` no longer lets a mirror move: it was archived, or
/// the ref protected, while both sides were being fetched and the pack uploaded. `false` if there is none.
async fn settle_refused(
    config: &RepoConfig,
    git_dir: &Path,
    pulled: &[PulledRef],
    settled: &mut [Option<Outcome>],
) -> Result<bool> {
    let mut found = false;
    for (pull, outcome) in pulled.iter().zip(settled).filter(|(_, o)| o.is_none()) {
        let expected = pull.expected.as_deref();
        if let Some(reason) = refuses_update(config, git_dir, &pull.ref_name, expected, &pull.sha).await? {
            *outcome = Some(Err(format!("refused by this repo's own policy: {reason}")));
            found = true;
        }
    }
    Ok(found)
}

/// Counts a landed write the way the pre-receive hook counts a push
/// (`mirror::hook`). Without the pack bytes the owner's quota would never
/// grow from mirrored data, and the quota check `mirror::policy` applies to a
/// pull could never trip. Any branch moves the last-push stamp, the default
/// one naming it when several moved; a tag doesn't (it surfaces as a release).
async fn account(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    git_dir: &Path,
    written: &[&PulledRef],
    head: Option<&str>,
    uploaded_bytes: u64,
) {
    let backend = ctx.backend();
    if uploaded_bytes > 0 {
        gitquarry_core::storage::settings::bump_pack_bytes(
            backend.as_ref(),
            &ctx.cipher,
            &resolved.uid,
            uploaded_bytes,
        )
        .await;
    }
    let branches = || {
        written
            .iter()
            .filter_map(|pull| Some((pull, pull.ref_name.strip_prefix("refs/heads/")?)))
    };
    let Some((pull, branch)) = branches()
        .find(|(pull, _)| head == Some(pull.ref_name.as_str()))
        .or_else(|| branches().next())
    else {
        return;
    };
    let range = match &pull.expected {
        Some(old) => format!("{old}..{}", pull.sha),
        None => pull.sha.clone(),
    };
    let commits = gitquarry_core::git::rev_list_count(git_dir, &range).await.unwrap_or(0);
    gitquarry_core::storage::settings::touch_last_push(
        backend.as_ref(),
        &ctx.cipher,
        &resolved.uid,
        commits.try_into().unwrap_or(u32::MAX),
        branch,
    )
    .await;
}
