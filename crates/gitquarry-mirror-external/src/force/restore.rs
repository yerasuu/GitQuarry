//! Putting back the sha a forced sync overwrote (`docs/external-mirror-concept.md`
//! §8.3): on the side that was overwritten, only while that side still holds
//! exactly what the force wrote, so a restore never overwrites anything a
//! user or a sync put there since.
//!
//! The mirror forgets the ref afterwards (`RefChanges::forget`): the two
//! sides differ again, as they did before the force, and the next sync
//! compares them without a remembered sha, which never moves a tag on its own
//! and settles a branch by ancestry alone.

use super::record::{self, ForcedOverwrite, ForcedStatus};
use crate::access::{self, ExternalMirror};
use crate::divergence::Side;
use crate::ref_state::RefChanges;
use crate::sweep_lease;
use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::Cas;
use gitquarry_wire::without_contents;
use std::path::Path;
use tracing::warn;

/// Audit action for a user putting back a sha a force overwrote.
pub const AUDIT_REF_FORCE_RESTORED: &str = "mirror.ref.force.restored";

/// Same bound as the other CAS loops of this crate.
const RESTORE_MAX_RETRIES: u32 = 8;

/// Which overwrite to undo, the way the record list shows it.
#[derive(Debug, Clone, Copy)]
pub struct ForceRestoreRequest<'a> {
    pub side: Side,
    pub ref_name: &'a str,
    pub overwritten_sha: &'a str,
}

/// Why a restore changed nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForceRestoreRefused {
    /// No restorable record of that side, ref and sha: never forced, already
    /// restored, past the mirror's retention, or on a remote the mirror no
    /// longer points at (`record::on_former_remote`).
    NoRecord,
    /// The side holds something other than what the force wrote (`None`: no
    /// such ref any more). A restore never overwrites it.
    Moved { sha: Option<String> },
    /// The overwritten sha, or history it reaches, is no longer in the repo's
    /// packs.
    ObjectsMissing,
    /// This repo's own push policy refuses the sha here.
    Policy(String),
    /// The repo is archived: neither side is restored, the forge's included.
    Archived,
    /// The repo is deleted: neither side is restored, the forge's included.
    Deleted,
    /// The mirror was changed, disabled or deleted since the caller read it.
    MirrorChanged,
}

impl std::fmt::Display for ForceRestoreRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoRecord => f.write_str(
                "no forced overwrite of that ref can be restored (none, restored, expired or on a former remote)",
            ),
            Self::Moved { sha: Some(sha) } => {
                write!(
                    f,
                    "the ref moved to {sha} since it was forced; a restore never overwrites that"
                )
            }
            Self::Moved { sha: None } => f.write_str("the ref no longer exists; a restore never recreates it"),
            Self::ObjectsMissing => f.write_str("the overwritten sha's objects are no longer in this repo"),
            Self::Policy(reason) => write!(f, "refused by this repo's own policy: {reason}"),
            Self::Archived => f.write_str("the repo is archived and read-only: unarchive it first"),
            Self::Deleted => f.write_str("the repo is deleted: restore it first"),
            Self::MirrorChanged => {
                f.write_str("the mirror was changed, disabled or deleted meanwhile: look at it again before restoring")
            }
        }
    }
}

impl std::error::Error for ForceRestoreRefused {}

/// What a restore did.
#[derive(Debug, Clone, PartialEq)]
pub struct ForceRestorePlan {
    pub record: ForcedOverwrite,
    /// The side already held the overwritten sha again: only the record was
    /// marked.
    pub already_there: bool,
}

/// Puts the overwritten sha back on the side a force overwrote, as `actor`,
/// marks the record [`ForcedStatus::Restored`] and audits it as
/// [`AUDIT_REF_FORCE_RESTORED`].
///
/// - Here: through this repo's push policy, by compare-and-swap on the
///   manifest only while it still holds the forced sha, then in the bare
///   repo.
/// - On the forge: `git push --atomic --force-with-lease=<ref>:<forced sha>`.
///
/// # Errors
///
/// [`ForceRestoreRefused`] when nothing was written; an unreachable forge or
/// a refusal by it, without the mirror's token; a bucket error; another server
/// on the same bucket that kept this repo's mirrors to itself
/// ([`sweep_lease`]), and then nothing ran.
pub async fn restore_overwritten(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    request: ForceRestoreRequest<'_>,
    actor: &str,
) -> Result<ForceRestorePlan> {
    let _sweep_guard = ctx.locks.lock(&crate::engine::sweep_lock_key(&resolved.uid)).await;
    let lease = sweep_lease::take(ctx, &resolved.uid).await?;
    let Some(restored) = lease
        .run(restore_unredacted(ctx, resolved, mirror, request, actor))
        .await
    else {
        bail!(sweep_lease::LOST);
    };
    restored.map_err(|e| match e.downcast_ref::<ForceRestoreRefused>() {
        Some(_) => e,
        None => anyhow::anyhow!(crate::git_remote::redact_secrets(
            &without_contents(&e),
            &[mirror.token.expose()]
        )),
    })
}

/// [`restore_overwritten`] once it is this caller's turn: it holds the repo's
/// sweep lock and its lease.
async fn restore_unredacted(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    request: ForceRestoreRequest<'_>,
    actor: &str,
) -> Result<ForceRestorePlan> {
    let same_mirror = async || {
        access::unchanged_since(ctx, &resolved.uid, mirror)
            .await?
            .ok_or_else(|| anyhow::Error::from(ForceRestoreRefused::MirrorChanged))
    };
    let mirror = &same_mirror().await?;
    let (name, record) = record::list_named(ctx.latest_backend().as_ref(), &ctx.cipher, &resolved.uid, &mirror.id)
        .await?
        .into_iter()
        .rev()
        .find(|(_, r)| {
            r.side == request.side
                && r.ref_name == request.ref_name
                && r.overwritten_sha == request.overwritten_sha
                && record::restorable(mirror, r)
        })
        .ok_or(ForceRestoreRefused::NoRecord)?;
    let served = ctx.open_mirror(resolved).await?;
    // Past the cache: a ref read as already restored when it isn't would settle
    // the record, and with it the history that only the record keeps.
    let current = match record.side {
        Side::Local => resolved
            .remote
            .get_latest_manifest()
            .await?
            .0
            .refs
            .remove(&record.ref_name),
        Side::Remote => remote_sha(ctx, mirror, &record.ref_name).await?,
    };
    let already_there = current.as_deref() == Some(record.overwritten_sha.as_str());
    if !already_there {
        if current.as_deref() != Some(record.written_sha.as_str()) {
            return Err(ForceRestoreRefused::Moved { sha: current }.into());
        }
        if !objects_present(resolved, &served.path, &record.overwritten_sha).await? {
            return Err(ForceRestoreRefused::ObjectsMissing.into());
        }
    }
    // Asked after the slow reads, so the answer is as fresh as the writes below.
    let config = resolved.remote.get_repo_config_uncached().await?;
    if config.deleted_at.is_some() {
        return Err(ForceRestoreRefused::Deleted.into());
    }
    if config.archived {
        return Err(ForceRestoreRefused::Archived.into());
    }
    same_mirror().await?;
    if !already_there {
        match record.side {
            Side::Local => restore_local(ctx, resolved, &served.path, &record).await?,
            Side::Remote => restore_remote(ctx, mirror, &served.path, &record).await?,
        }
    }
    mark_restored(ctx, resolved, &mirror.id, &name, actor).await?;
    let mut unsettled = RefChanges::default();
    unsettled.forget(&record.ref_name);
    if let Err(e) = unsettled.write(ctx, &resolved.uid, mirror).await {
        warn!(repo = %resolved.uid, mirror = %mirror.id, ref_name = %record.ref_name, error = %without_contents(&e), "restored, couldn't update what the mirror remembers of it");
    }
    super::audit(
        ctx,
        resolved,
        actor,
        AUDIT_REF_FORCE_RESTORED,
        format!(
            "{}: {} {} {} -> {}",
            mirror.id,
            record.side.as_str(),
            record.ref_name,
            record.written_sha,
            record.overwritten_sha
        ),
    )
    .await;
    Ok(ForceRestorePlan { record, already_there })
}

/// The command that puts the overwritten sha back on the forge by hand, for
/// a remote-side record, from any clone that still has that sha: the same
/// lease the restore button uses. The URL is the stored one, which never
/// carries the token. `None` for a record on a remote that URL no longer names.
pub fn remote_recovery_command(mirror: &ExternalMirror, record: &ForcedOverwrite) -> Option<String> {
    (record.side == Side::Remote && !record::on_former_remote(mirror, record)).then(|| {
        format!(
            "git push --atomic --force-with-lease={ref_name}:{written} {url} {overwritten}:{ref_name}",
            ref_name = record.ref_name,
            written = record.written_sha,
            url = crate::git_remote::redact_url(&mirror.remote_url),
            overwritten = record.overwritten_sha,
        )
    })
}

async fn remote_sha(ctx: &AppContext, mirror: &ExternalMirror, ref_name: &str) -> Result<Option<String>> {
    let (settings, _etag) =
        gitquarry_core::storage::settings::get_settings(ctx.latest_backend().as_ref(), &ctx.cipher).await?;
    crate::validate::check_host_allowed(&mirror.remote_url, &crate::validate::effective_allowed_hosts(&settings))?;
    Ok(
        crate::git_remote::ls_remote_refs(&mirror.remote_url, mirror.token.expose())
            .await?
            .remove(ref_name),
    )
}

/// Whether `sha` and its history are in the served mirror, after fetching
/// any pack of the bucket it lacks: the pack [`super::keep_objects`] uploaded
/// changes no ref, so a mirror already in line with the manifest never
/// downloaded it.
pub(crate) async fn objects_present(resolved: &ResolvedRepo, served: &Path, sha: &str) -> Result<bool> {
    if gitquarry_core::git::objects_complete(served, sha).await? {
        return Ok(true);
    }
    let local = gitquarry_core::git::local_pack_names(served).await?;
    let dest = gitquarry_core::git::objects_pack_dir(served);
    for base_name in resolved.remote.list_pack_names().await? {
        if !local.contains(&base_name) {
            resolved.remote.download_pack(&base_name, &dest).await?;
        }
    }
    gitquarry_core::git::objects_complete(served, sha).await
}

async fn restore_local(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    served: &Path,
    record: &ForcedOverwrite,
) -> Result<()> {
    let (ref_name, back, forced) = (&record.ref_name, &record.overwritten_sha, &record.written_sha);
    let gate = gitquarry_core::mirror::policy::InboundGate::load(ctx, resolved).await?;
    if let Some(reason) = gate.check(ctx, served, ref_name, Some(forced), back).await? {
        return Err(ForceRestoreRefused::Policy(reason).into());
    }
    for attempt in 1..=RESTORE_MAX_RETRIES {
        let (mut manifest, etag) = resolved.remote.get_latest_manifest().await?;
        let current = manifest.refs.get(ref_name).cloned();
        if current.as_deref() != Some(forced.as_str()) {
            return Err(ForceRestoreRefused::Moved { sha: current }.into());
        }
        manifest.refs.insert(ref_name.clone(), back.clone());
        match resolved.remote.put_manifest(&manifest, etag.as_deref()).await? {
            Cas::Ok => {
                // Best-effort: the manifest is what every reader goes by,
                // and the next `open_mirror` brings the bare repo in line.
                if let Err(e) = gitquarry_core::git::update_ref(served, ref_name, back).await {
                    warn!(repo = %resolved.uid, ref_name, error = %without_contents(&e), "restored in the manifest, not yet in the bare repo");
                }
                return Ok(());
            }
            Cas::Conflict if attempt < RESTORE_MAX_RETRIES => gitquarry_core::storage::cas_retry_backoff(attempt).await,
            Cas::Conflict => break,
        }
    }
    bail!(
        "too many CAS conflicts restoring '{ref_name}' in the manifest (giving up after {RESTORE_MAX_RETRIES} attempts)"
    )
}

/// [git-push: --force-with-lease](https://git-scm.com/docs/git-push#Documentation/git-push.txt---force-with-leaseltrefnamegtltexpectgt):
/// the forge takes it only while it still holds the forced sha.
async fn restore_remote(
    ctx: &AppContext,
    mirror: &ExternalMirror,
    served: &Path,
    record: &ForcedOverwrite,
) -> Result<()> {
    let ref_name = &record.ref_name;
    let pushed = crate::git_remote::push_atomic_with_leases(
        served,
        &mirror.remote_url,
        mirror.token.expose(),
        &[(ref_name.clone(), record.written_sha.clone())],
        &[format!("{}:{ref_name}", record.overwritten_sha)],
        ctx.mirror_pack_memory,
    )
    .await;
    let Err(e) = pushed else {
        return Ok(());
    };
    let now = crate::git_remote::ls_remote_refs(&mirror.remote_url, mirror.token.expose())
        .await
        .ok()
        .map(|mut refs| refs.remove(ref_name));
    match now {
        Some(now) if now.as_deref() != Some(record.written_sha.as_str()) => {
            Err(ForceRestoreRefused::Moved { sha: now }.into())
        }
        _ => Err(e.context("the forge refused the restore")),
    }
}

/// Marks the record restored by compare-and-swap, so two restores of one
/// record can't both count.
async fn mark_restored(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror_id: &str,
    name: &str,
    actor: &str,
) -> Result<()> {
    let backend = ctx.backend();
    let collection = record::forced_collection(&resolved.uid, mirror_id);
    for attempt in 1..=RESTORE_MAX_RETRIES {
        let (stored, etag) = collection
            .get::<ForcedOverwrite>(backend.as_ref(), &ctx.cipher, name)
            .await?;
        let Some(mut stored) = stored.filter(|r| r.status == ForcedStatus::Applied) else {
            return Err(ForceRestoreRefused::NoRecord.into());
        };
        stored.status = ForcedStatus::Restored;
        stored.restored_by = Some(actor.to_string());
        stored.restored_at = Some(record::now());
        match collection
            .put(backend.as_ref(), &ctx.cipher, name, &stored, etag.as_deref())
            .await?
        {
            Cas::Ok => return Ok(()),
            Cas::Conflict if attempt < RESTORE_MAX_RETRIES => gitquarry_core::storage::cas_retry_backoff(attempt).await,
            Cas::Conflict => break,
        }
    }
    bail!("too many CAS conflicts marking the forced-overwrite record '{name}' restored")
}
