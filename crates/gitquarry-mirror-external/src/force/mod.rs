//! Forced sync of one diverged ref (#296, `docs/external-mirror-concept.md`
//! §8.3 and §10): one side is made equal to the other, overwriting whatever
//! that side had, on a user's explicit, confirmed request.
//!
//! [`preview_force`] and [`apply_force`] are separate on purpose: the preview
//! shows both shas and the commits the overwritten side would lose, and the
//! apply takes those two shas back as its pins, so it only ever overwrites
//! exactly what the user looked at. Both run every check; the apply adds the
//! typed confirmation and, for the branch `HEAD` points at, a second one.
//!
//! - [`ForceDirection::LocalWins`] overwrites the remote with
//!   `git push --atomic --force-with-lease=<ref>:<remote pin>`, so a remote
//!   that moved after the preview refuses the push.
//! - [`ForceDirection::RemoteWins`] overwrites this repo's ref by
//!   compare-and-swap on the manifest against the local pin, through the
//!   repo's own push policy (`InboundGate`).
//!
//! Nothing is forced in an archived or deleted repo, and protected branches and tags are
//! never forced, in either direction; neither is a ref outside the mirror's
//! patterns or a side the mirror's direction can't write. The only other caller is a sync whose mirror sets a
//! conflict level other than `Manual` (#298, `engine::sync_mirror_once`): it
//! goes through the same checks, record and lease, never under the
//! pre-serve trigger and never on the branch `HEAD` points at.
//!
//! # Recovery
//!
//! Before anything is overwritten a [`ForcedOverwrite`] record is written
//! with the overwritten sha, kept for the mirror's
//! [`ExternalMirror::applied_retention`]; [`restore_overwritten`] puts that
//! sha back while the record is restorable. The objects stay in the repo's
//! packs in the bucket: the local side's already are, and for the remote side
//! the force uploads a pack of what only the remote had, after the record and
//! before the push. `gitquarry repack` keeps both through [`restore_points`].

pub(crate) mod command;
mod record;
mod restore;

pub use record::{
    ForcedOverwrite, ForcedRestorePoint, ForcedStatus, list_forced, on_former_remote, restorable, restore_points,
};
pub(crate) use record::{list_named, purge_expired};
pub(crate) use restore::objects_present;
pub use restore::{
    AUDIT_REF_FORCE_RESTORED, ForceRestorePlan, ForceRestoreRefused, ForceRestoreRequest, remote_recovery_command,
    restore_overwritten,
};

use crate::access::{self, ExternalMirror, OnDiverge};
use crate::divergence::{
    CommitPage, DiffLimits, Divergence, DivergenceRefused, MirrorRefName, Offsets, Pins, Side, Workspace,
};
use crate::pulled_refs::{MANIFEST_CAS_MAX_RETRIES, Persisted, PulledRef, announce_packs, persist_pulled_refs};
use crate::ref_state::RefChanges;
use crate::sweep_lease;
use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_wire::without_contents;
use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use tracing::{info, warn};

/// Audit action for a user forcing one side of a mirror's ref.
pub const AUDIT_REF_FORCE: &str = "mirror.ref.force";

/// Most forces one mirror may apply in [`FORCE_CAP_WINDOW`]. A user forces
/// one ref per action, so this only bites on something scripted or a loop
/// gone wrong, which is exactly when stopping matters more than finishing.
pub const MAX_FORCES_PER_WINDOW: usize = 10;

/// The window [`MAX_FORCES_PER_WINDOW`] counts over, in seconds.
pub const FORCE_CAP_WINDOW: u64 = 24 * 60 * 60;

/// Which side's version of the ref survives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForceDirection {
    /// This repo's version replaces the remote's.
    LocalWins,
    /// The remote's version replaces this repo's.
    RemoteWins,
}

impl ForceDirection {
    /// The side whose sha is replaced.
    pub fn overwritten(self) -> Side {
        match self {
            ForceDirection::LocalWins => Side::Remote,
            ForceDirection::RemoteWins => Side::Local,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ForceDirection::LocalWins => "local_wins",
            ForceDirection::RemoteWins => "remote_wins",
        }
    }
}

impl FromStr for ForceDirection {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "local_wins" => Ok(ForceDirection::LocalWins),
            "remote_wins" => Ok(ForceDirection::RemoteWins),
            _ => bail!("invalid force direction: {s:?}"),
        }
    }
}

/// One forced sync, as the user asked for it.
#[derive(Debug, Clone)]
pub struct ForceRequest<'a> {
    pub ref_name: &'a MirrorRefName,
    pub direction: ForceDirection,
    /// The two shas a preview showed. Optional for [`preview_force`] (a
    /// first look), required by [`apply_force`].
    pub pins: Option<Pins<'a>>,
    pub limits: DiffLimits,
}

/// What the user confirmed besides clicking.
#[derive(Debug, Clone, Copy)]
pub struct ForceConfirmation<'a> {
    /// Must equal the full ref name exactly.
    pub typed_ref_name: &'a str,
    /// The separate confirmation the branch `HEAD` points at needs.
    pub confirm_head: bool,
}

/// Why a force changed nothing. A side that moved since the preview is
/// [`DivergenceRefused::Moved`] instead, the same as for the difference view,
/// and so are the other refusals of opening the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForceRefused {
    /// An apply without the shas a preview showed.
    NotPreviewed,
    /// Both sides already hold the same sha.
    InSync,
    /// One side's commit is an ancestor of the other's: a fast-forward, not
    /// a divergence, so forcing would only rewind the side that is ahead.
    NotDiverged,
    /// The mirror's direction can't write the side that would be overwritten.
    DirectionForbids,
    /// A protected branch or tag of this repo. Never forced.
    Protected,
    /// The branch `HEAD` points at, without its separate confirmation.
    HeadNeedsConfirmation,
    /// The typed name isn't the ref's full name.
    ConfirmationMismatch,
    /// [`MAX_FORCES_PER_WINDOW`] forces of this mirror in the last
    /// [`FORCE_CAP_WINDOW`] seconds.
    Capped { cap: usize },
    /// This repo's own push policy refuses the remote's sha here.
    Policy(String),
    /// The repo is archived: neither side is forced, the forge's included.
    Archived,
    /// The repo is deleted: neither side is forced, the forge's included.
    Deleted,
    /// The mirror was changed, disabled or deleted since the caller read it, so
    /// this may not be what was asked for any more.
    MirrorChanged,
}

impl fmt::Display for ForceRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPreviewed => f.write_str("a force needs the two shas its preview showed"),
            Self::InSync => f.write_str("both sides already hold the same sha"),
            Self::NotDiverged => f.write_str("one side is only ahead of the other, not diverged from it"),
            Self::DirectionForbids => f.write_str("the mirror's direction can't write that side"),
            Self::Protected => f.write_str("a protected branch or tag is never forced"),
            Self::HeadNeedsConfirmation => f.write_str("the default branch needs its own confirmation"),
            Self::ConfirmationMismatch => f.write_str("the typed name isn't the ref's full name"),
            Self::Capped { cap } => write!(f, "this mirror already forced {cap} refs in the last 24 hours"),
            Self::Policy(reason) => write!(f, "refused by this repo's own policy: {reason}"),
            Self::Archived => f.write_str("the repo is archived and read-only: unarchive it first"),
            Self::Deleted => f.write_str("the repo is deleted: restore it first"),
            Self::MirrorChanged => {
                f.write_str("the mirror was changed, disabled or deleted meanwhile: look at it again before forcing")
            }
        }
    }
}

impl std::error::Error for ForceRefused {}

/// What [`apply_force`] would do, with every check it makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForcePreview {
    pub direction: ForceDirection,
    /// Both sides and, when both lead to commits, the first page of each
    /// side's own commits.
    pub divergence: Divergence,
    /// The ref is the branch `HEAD` points at: the apply needs
    /// [`ForceConfirmation::confirm_head`].
    pub is_head: bool,
}

impl ForcePreview {
    pub fn overwritten_sha(&self) -> &str {
        match self.direction.overwritten() {
            Side::Local => &self.divergence.local.sha,
            Side::Remote => &self.divergence.remote.sha,
        }
    }

    pub fn written_sha(&self) -> &str {
        match self.direction.overwritten() {
            Side::Local => &self.divergence.remote.sha,
            Side::Remote => &self.divergence.local.sha,
        }
    }

    /// The commits only the overwritten side has, which it loses; `None`
    /// when a side leads to a tree or a blob.
    pub fn lost_commits(&self) -> Option<&CommitPage> {
        let comparison = self.divergence.comparison.as_ref()?;
        Some(match self.direction.overwritten() {
            Side::Local => &comparison.local_commits,
            Side::Remote => &comparison.remote_commits,
        })
    }
}

/// Every check of a force, without writing anything: the ref in the mirror's
/// patterns, the direction, the repo not archived nor deleted, protection, the cap, both
/// sides present and different (and, with pins, unmoved), a branch's two commits diverged
/// (neither an ancestor of the other), and for
/// [`ForceDirection::RemoteWins`] the repo's push policy. Fetches the remote
/// ref into a private workspace (see [`Workspace`]) to describe both sides.
///
/// # Errors
///
/// [`ForceRefused`] or [`DivergenceRefused`] for the cases they name; an
/// unreachable forge or a git failure, without the mirror's token.
pub async fn preview_force(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    request: &ForceRequest<'_>,
) -> Result<ForcePreview> {
    let prepared = prepare(ctx, resolved, mirror, request).await?;
    Ok(ForcePreview {
        direction: request.direction,
        divergence: prepared.workspace.summary(Offsets::default()).await?,
        is_head: prepared.is_head,
    })
}

/// Overwrites the side `request.direction` names with the other side's sha,
/// as `actor`, after every check of [`preview_force`] against the request's
/// pins, and returns the record that can undo it.
///
/// Holds the repo's sweep lock and its lease ([`sweep_lease`]) throughout, so
/// no sync of this repo's mirrors interleaves with it, neither here nor in
/// another process on the bucket: the command runs beside the server. `mirror`
/// is compared with the stored one once it is this force's turn, and again right
/// before the overwrite. The
/// record is written before the overwrite and removed again if the overwrite
/// doesn't happen; the mirror then remembers the ref as synced at the written
/// sha. Audited as [`AUDIT_REF_FORCE`].
///
/// # Errors
///
/// [`ForceRefused`]; [`DivergenceRefused::Moved`] when a side moved since the
/// preview, including a remote that moved between the fetch and the push
/// (the lease); an unreachable forge or a git or bucket failure, without the
/// mirror's token. Nothing is overwritten in any of these cases, except that
/// a bucket or a forge which stops answering, or a lease lost on the way, can
/// leave it unknown; the record then stays. Another server that kept this
/// repo's mirrors to itself: nothing ran.
pub async fn apply_force(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    request: &ForceRequest<'_>,
    confirmation: ForceConfirmation<'_>,
    actor: &str,
) -> Result<ForcedOverwrite> {
    let Some(pins) = request.pins else {
        return Err(ForceRefused::NotPreviewed.into());
    };
    if confirmation.typed_ref_name != request.ref_name.as_str() {
        return Err(ForceRefused::ConfirmationMismatch.into());
    }
    let _sweep_guard = ctx.locks.lock(&crate::engine::sweep_lock_key(&resolved.uid)).await;
    let lease = sweep_lease::take(ctx, &resolved.uid).await?;
    let by = ForcedBy::User {
        actor,
        confirm_head: confirmation.confirm_head,
    };
    let forced = async {
        let mirror = same_mirror(ctx, resolved, mirror).await?;
        force_pinned(ctx, resolved, &mirror, request, pins, by).await
    };
    match lease.run(forced).await {
        Some(forced) => forced,
        None => bail!(sweep_lease::LOST),
    }
}

/// The force a conflict level other than `Manual` applies on its own during a
/// sync (#298): every check, the record and the lease of [`apply_force`],
/// with `mirror:<id>` as the actor and `level` kept on the record and in the
/// audit detail. The branch `HEAD` points at is refused
/// ([`ForceRefused::HeadNeedsConfirmation`]): nobody is there to give its
/// confirmation.
///
/// The caller holds the repo's sweep lock and its lease (the sync does, through
/// `engine::sync_repo_mirrors` or `engine::sync_one_mirror_now`) and must
/// not hold the repo's own lock, which the workspace takes shared.
pub(crate) async fn apply_policy(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    request: &ForceRequest<'_>,
    pins: Pins<'_>,
    level: OnDiverge,
) -> Result<ForcedOverwrite> {
    let mirror = same_mirror(ctx, resolved, mirror).await?;
    force_pinned(ctx, resolved, &mirror, request, pins, ForcedBy::Policy(level)).await
}

/// `mirror` as stored now.
///
/// # Errors
///
/// [`ForceRefused::MirrorChanged`]; the mirror can't be read.
async fn same_mirror(ctx: &AppContext, resolved: &ResolvedRepo, mirror: &ExternalMirror) -> Result<ExternalMirror> {
    access::unchanged_since(ctx, &resolved.uid, mirror)
        .await?
        .ok_or_else(|| ForceRefused::MirrorChanged.into())
}

/// Who asked for a force, which decides the actor, the `HEAD` confirmation
/// and what the record and the audit say about it.
#[derive(Clone, Copy)]
enum ForcedBy<'a> {
    User { actor: &'a str, confirm_head: bool },
    Policy(OnDiverge),
}

async fn force_pinned(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    request: &ForceRequest<'_>,
    pins: Pins<'_>,
    by: ForcedBy<'_>,
) -> Result<ForcedOverwrite> {
    let prepared = prepare(ctx, resolved, mirror, request).await?;
    let (actor, confirm_head, policy) = match by {
        ForcedBy::User { actor, confirm_head } => (actor.to_string(), confirm_head, None),
        ForcedBy::Policy(level) => (format!("mirror:{}", mirror.id), false, Some(level)),
    };
    if prepared.is_head && !confirm_head {
        return Err(ForceRefused::HeadNeedsConfirmation.into());
    }
    let ref_name = request.ref_name.as_str();
    let side = request.direction.overwritten();
    let (overwritten, written) = match side {
        Side::Local => (pins.local, pins.remote),
        Side::Remote => (pins.remote, pins.local),
    };
    let wanted = ForcedOverwrite {
        ref_name: ref_name.to_string(),
        side,
        overwritten_sha: overwritten.to_string(),
        written_sha: written.to_string(),
        created_at: String::new(),
        forced_by: actor.clone(),
        policy,
        status: ForcedStatus::Applied,
        restored_by: None,
        restored_at: None,
        remote_generation: mirror.remote_generation.clone(),
    };
    let workspace = &prepared.workspace;
    let forced = match side {
        Side::Remote => force_remote(ctx, resolved, mirror, workspace, &wanted, confirm_head).await,
        Side::Local => force_local(ctx, resolved, mirror, workspace, &wanted, confirm_head).await,
    }
    .map_err(|e| match e.is::<DivergenceRefused>() || e.is::<ForceRefused>() {
        true => e,
        false => anyhow::anyhow!(crate::git_remote::redact_secrets(
            &without_contents(&e),
            &[mirror.token.expose()]
        )),
    })?;
    info!(repo = %resolved.uid, mirror = %mirror.id, ref_name, side = side.as_str(), actor, policy = policy.map(OnDiverge::as_str), "forced a mirror ref");
    let mut synced = RefChanges::default();
    synced.synced(ref_name, written);
    if let Err(e) = synced.write(ctx, &resolved.uid, mirror).await {
        warn!(repo = %resolved.uid, mirror = %mirror.id, ref_name, error = %without_contents(&e), "forced, but couldn't record the ref as synced");
    }
    let mut detail = format!("{}: {} {ref_name} {overwritten} -> {written}", mirror.id, side.as_str());
    if let Some(level) = policy {
        detail.push_str(&format!(" (automatic: on divergence {})", level.as_str()));
    }
    audit(ctx, resolved, &actor, AUDIT_REF_FORCE, detail).await;
    Ok(forced)
}

struct Prepared {
    workspace: Workspace,
    is_head: bool,
}

/// Whether `ref_name` is the branch `HEAD` points at. Read past the cache, as
/// everything that guards the overwrite: another process may have just
/// protected the ref, or made it the default branch.
///
/// # Errors
///
/// [`ForceRefused::Deleted`], [`ForceRefused::Archived`] or [`ForceRefused::Protected`]; the repo's config
/// or refs can't be read.
async fn unprotected_is_head(resolved: &ResolvedRepo, ref_name: &str) -> Result<bool> {
    let config = resolved.remote.get_repo_config_uncached().await?;
    if config.deleted_at.is_some() {
        return Err(ForceRefused::Deleted.into());
    }
    if config.archived {
        return Err(ForceRefused::Archived.into());
    }
    let protected = match (
        ref_name.strip_prefix("refs/heads/"),
        ref_name.strip_prefix("refs/tags/"),
    ) {
        (Some(branch), _) => config.protected_branches.contains(branch),
        (_, Some(tag)) => config.protected_tags.contains(tag),
        (None, None) => false,
    };
    if protected {
        return Err(ForceRefused::Protected.into());
    }
    Ok(resolved.remote.get_manifest_uncached().await?.head.as_deref() == Some(ref_name))
}

/// [`prepare`]'s checks of the ref itself once more, right before the
/// overwrite: fetching and storing the histories in between can take minutes.
async fn still_allowed(resolved: &ResolvedRepo, ref_name: &str, confirm_head: bool) -> Result<()> {
    if unprotected_is_head(resolved, ref_name).await? && !confirm_head {
        return Err(ForceRefused::HeadNeedsConfirmation.into());
    }
    Ok(())
}

async fn prepare(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    request: &ForceRequest<'_>,
) -> Result<Prepared> {
    let ref_name = request.ref_name.as_str();
    let writable = match request.direction.overwritten() {
        Side::Local => mirror.direction.allows_pull(),
        Side::Remote => mirror.direction.allows_push(),
    };
    if !writable {
        return Err(ForceRefused::DirectionForbids.into());
    }
    let is_head = unprotected_is_head(resolved, ref_name).await?;
    if record::applied_since(ctx, &resolved.uid, &mirror.id, FORCE_CAP_WINDOW).await? >= MAX_FORCES_PER_WINDOW {
        return Err(ForceRefused::Capped {
            cap: MAX_FORCES_PER_WINDOW,
        }
        .into());
    }
    if request.pins.is_some_and(|p| p.local == p.remote) {
        return Err(ForceRefused::InSync.into());
    }
    let workspace = Workspace::open(
        ctx,
        resolved,
        mirror,
        request.ref_name,
        request.pins,
        request.limits.clone(),
    )
    .await?;
    let (local, remote) = (workspace.sha(Side::Local), workspace.sha(Side::Remote));
    if local == remote {
        return Err(ForceRefused::InSync.into());
    }
    // Checked here rather than trusted from the sync's plan, so a caller that
    // reached a force by another path can't rewind a side that was only
    // ahead. Tags are left out: a tag on another object is a move even when
    // one commit descends from the other (`engine::plan_moved_tag`).
    let git_dir = workspace.git_dir();
    if !ref_name.starts_with("refs/tags/")
        && (gitquarry_core::git::is_ancestor(git_dir, local, remote).await?
            || gitquarry_core::git::is_ancestor(git_dir, remote, local).await?)
    {
        return Err(ForceRefused::NotDiverged.into());
    }
    if request.direction == ForceDirection::RemoteWins {
        let gate = gitquarry_core::mirror::policy::InboundGate::load(ctx, resolved).await?;
        if let Some(reason) = gate.check(ctx, git_dir, ref_name, Some(local), remote).await? {
            return Err(ForceRefused::Policy(reason).into());
        }
    }
    Ok(Prepared { workspace, is_head })
}

/// [`ForceDirection::LocalWins`]: the record, then what only the remote has
/// goes to the bucket, so the overwritten sha stays restorable, then the push
/// under a lease on the remote pin.
///
/// In that order because a repack deletes every pack it listed once it has
/// read the records: one that lists the overwritten history's pack must find
/// its record.
async fn force_remote(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    workspace: &Workspace,
    wanted: &ForcedOverwrite,
    confirm_head: bool,
) -> Result<ForcedOverwrite> {
    let ref_name = &wanted.ref_name;
    let (name, record) = record::record_forced(ctx, &resolved.uid, &mirror.id, wanted).await?;
    // A pack nothing references if the push then fails: it costs storage
    // until the next `gitquarry repack`, which drops it, and nothing else.
    let kept = keep_objects(ctx, resolved, workspace.git_dir(), &wanted.overwritten_sha).await;
    let ready = match kept {
        Ok(()) => still_allowed(resolved, ref_name, confirm_head).await,
        Err(e) => Err(e),
    };
    let ready = match ready {
        Ok(()) => same_mirror(ctx, resolved, mirror).await.map(|_same| ()),
        Err(e) => Err(e),
    };
    if let Err(e) = ready {
        discard_record(ctx, resolved, mirror, &name).await;
        return Err(e);
    }
    let pushed = crate::git_remote::push_atomic_with_leases(
        workspace.git_dir(),
        &mirror.remote_url,
        mirror.token.expose(),
        &[(ref_name.clone(), wanted.overwritten_sha.clone())],
        &[format!("{}:{ref_name}", wanted.written_sha)],
        ctx.mirror_pack_memory,
    )
    .await;
    let Err(e) = pushed else {
        return Ok(record);
    };
    // Asked again rather than read off git's text, whose wording for a lost
    // lease differs between transports and versions, and which can be about an
    // answer lost after the forge took the push. Without its record a repack
    // drops the overwritten history, so the record only goes once the forge
    // shows that this force didn't land.
    let now = match crate::git_remote::ls_remote_refs(&mirror.remote_url, mirror.token.expose()).await {
        Ok(mut refs) => refs.remove(ref_name),
        Err(unread) => {
            let unread = crate::git_remote::redact_secrets(&without_contents(&unread), &[mirror.token.expose()]);
            warn!(repo = %resolved.uid, mirror = %mirror.id, ref_name, error = %unread, "couldn't tell whether a force landed, its record is kept");
            return Err(e.context("the forced push failed, and the forge doesn't say whether it landed"));
        }
    };
    if now.as_deref() == Some(wanted.written_sha.as_str()) {
        return Ok(record);
    }
    discard_record(ctx, resolved, mirror, &name).await;
    if now.as_deref() == Some(wanted.overwritten_sha.as_str()) {
        Err(e.context("the forge refused the forced push"))
    } else {
        Err(DivergenceRefused::Moved(Side::Remote).into())
    }
}

/// Uploads a pack of what `sha` reaches that no ref of the manifest does, so
/// the bucket holds a history only a record names: the remote's overwritten
/// one, or one never stored (`crate::deletion::keep_unsaved`). Counted against
/// the owner's quota like any pack. `git_dir` has all of it.
///
/// The pack leaves out what the refs reach, and there is no manifest write to
/// conflict if one of them goes meanwhile and a repack drops its objects. So
/// the refs are read again after the upload: if they are the same, everything
/// the pack left out is still in the bucket, and any repack that starts later
/// finds the pack and the record.
///
/// # Errors
///
/// A bucket or git failure, refs that changed during every attempt, or a purge
/// of the repo. The purge leaves no pack of this in the bucket; the record is
/// the caller's to discard.
pub(crate) async fn keep_objects(ctx: &AppContext, resolved: &ResolvedRepo, git_dir: &Path, sha: &str) -> Result<()> {
    let mut uploaded = BTreeSet::new();
    let stored = store_history(ctx, resolved, git_dir, sha, &mut uploaded).await;
    // After a failure too: a purge is one of the reasons for it.
    if resolved.remote.discard_if_purged(&uploaded).await? {
        bail!("the repo is gone, the history of {sha} was not stored");
    }
    stored?;
    if !uploaded.is_empty() {
        announce_packs(ctx, resolved);
    }
    Ok(())
}

/// Adds to `uploaded` every pack that may have reached the bucket, also when it
/// fails.
async fn store_history(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    git_dir: &Path,
    sha: &str,
    uploaded: &mut BTreeSet<String>,
) -> Result<()> {
    let mut manifest = resolved.remote.get_manifest_uncached().await?;
    for attempt in 1..=MANIFEST_CAS_MAX_RETRIES {
        let mut tips: Vec<String> = manifest.refs.values().cloned().collect();
        // git refuses to exclude a tip pushed since the workspace was opened.
        let absent = gitquarry_core::git::missing_objects(git_dir, tips.iter().map(String::as_str)).await?;
        tips.retain(|tip| !absent.contains(tip));
        let scratch = gitquarry_core::git::scratch_dir(git_dir)?;
        if let Some(pack) =
            gitquarry_core::git::pack_objects_for_tips(git_dir, [sha], &tips, scratch.path(), ctx.mirror_pack_memory)
                .await?
        {
            let bytes = tokio::fs::metadata(&pack.pack_path).await.map_or(0, |m| m.len());
            uploaded.insert(pack.base_name.clone());
            resolved
                .remote
                .upload_pack(&pack.base_name, &pack.pack_path, &pack.idx_path)
                .await?;
            gitquarry_core::storage::settings::bump_pack_bytes(
                ctx.backend().as_ref(),
                &ctx.cipher,
                &resolved.uid,
                bytes,
            )
            .await;
        }
        let now = resolved.remote.get_manifest_uncached().await?;
        if now.refs == manifest.refs {
            return Ok(());
        }
        manifest = now;
        gitquarry_core::storage::cas_retry_backoff(attempt).await;
    }
    bail!("this repo's refs kept changing while the history of {sha} was being stored")
}

/// [`ForceDirection::RemoteWins`]: the remote's objects are packed from the
/// workspace and the manifest moved only while it still holds the local pin.
/// The served mirror isn't touched (its lock is only shared here); its next
/// open brings it in line with the manifest.
async fn force_local(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    workspace: &Workspace,
    wanted: &ForcedOverwrite,
    confirm_head: bool,
) -> Result<ForcedOverwrite> {
    let ref_name = &wanted.ref_name;
    same_mirror(ctx, resolved, mirror).await?;
    let (name, record) = record::record_forced(ctx, &resolved.uid, &mirror.id, wanted).await?;
    let moved = PulledRef {
        ref_name: ref_name.clone(),
        sha: wanted.written_sha.clone(),
        expected: Some(wanted.overwritten_sha.clone()),
        unless_head: !confirm_head,
    };
    let persisted = persist_pulled_refs(ctx, resolved, mirror, workspace.git_dir(), &[moved], None)
        .await
        .pop();
    // A purge that listed the repo before the record was written doesn't
    // delete it, whatever became of the ref.
    if purged_meanwhile(resolved).await {
        discard_record(ctx, resolved, mirror, &name).await;
        bail!("the repo is gone, '{ref_name}' was not forced");
    }
    let (error, may_have_landed) = match persisted {
        Some(Ok(Persisted::Written)) => return Ok(record),
        Some(Err(error)) => (error, true),
        // Somebody else's move: this force overwrote nothing to restore.
        Some(Ok(Persisted::AlreadyThere)) | None => (format!("'{ref_name}' was not moved by this force"), false),
    };
    // Without its record a repack drops the overwritten history, so the record
    // only goes once the manifest shows that this force didn't land, nor will.
    let now = match resolved.remote.settle_manifest().await {
        Ok(manifest) => manifest.refs.get(ref_name).cloned(),
        Err(e) => {
            warn!(repo = %resolved.uid, mirror = %mirror.id, ref_name, error = %without_contents(&e), "couldn't tell whether a force landed, its record is kept");
            return Err(anyhow::anyhow!(error));
        }
    };
    if may_have_landed && now.as_deref() == Some(wanted.written_sha.as_str()) {
        return Ok(record);
    }
    discard_record(ctx, resolved, mirror, &name).await;
    if now.as_deref() == Some(wanted.overwritten_sha.as_str()) {
        // Which of these it was, for a caller that asks for the confirmation.
        still_allowed(resolved, ref_name, confirm_head).await?;
        same_mirror(ctx, resolved, mirror).await?;
        Err(anyhow::anyhow!(error))
    } else {
        Err(DivergenceRefused::Moved(Side::Local).into())
    }
}

/// Whether the repo was purged while a run on one of its mirrors was writing.
/// `false` when it can't be told: what the run recorded then stays, as it does
/// whenever a force may have landed.
pub(crate) async fn purged_meanwhile(resolved: &ResolvedRepo) -> bool {
    match resolved.remote.discard_if_purged(&BTreeSet::new()).await {
        Ok(purged) => purged,
        Err(e) => {
            warn!(repo = %resolved.uid, error = %without_contents(&e), "couldn't tell whether the repo was purged during a mirror's run");
            false
        }
    }
}

async fn discard_record(ctx: &AppContext, resolved: &ResolvedRepo, mirror: &ExternalMirror, name: &str) {
    if let Err(e) = record::discard(ctx, &resolved.uid, &mirror.id, name).await {
        warn!(repo = %resolved.uid, mirror = %mirror.id, record = name, error = %without_contents(&e), "the force didn't happen, but its record couldn't be removed");
    }
}

/// Best-effort like every audit write, against the repo's name. The detail
/// carries the mirror id, the side, the ref and shas, never the URL or token.
async fn audit(ctx: &AppContext, resolved: &ResolvedRepo, actor: &str, action: &str, detail: String) {
    let repo = match resolved.remote.get_repo_config().await {
        Ok((config, _etag)) if !config.full_name.is_empty() => config.full_name,
        _ => resolved.uid.to_string(),
    };
    gitquarry_core::storage::audit::record(ctx.backend().as_ref(), &ctx.cipher, actor, action, &repo, Some(detail))
        .await;
}
