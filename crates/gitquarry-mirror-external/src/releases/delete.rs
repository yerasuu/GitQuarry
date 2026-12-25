//! Release deletions (§9.5): a release linked and then deleted on one side
//! is deleted on the other, under the mirror's `deletions` mode, direction,
//! tag patterns and per-run cap, the same rules a deleted ref follows (§7).
//!
//! `Auto` deletes; `Confirm` queues the deletion (`deletion::PendingRelease`)
//! and deletes it once a user approved it, against the etag, sha256 or forge
//! id it was judged on (`confirm`). A local deletion goes to the release trash
//! (`Remote::trash_release_at`, §8.2) so it can be restored; a forge deletion
//! is only issued for the release id the link recorded, found again in a
//! fresh listing and read once more right before. A survivor holding an asset
//! the last sync didn't leave on both sides is a conflict, never deleted.
//!
//! An asset linked and then deleted on one side (§9.3) follows the same
//! rules and shares the same cap: a local one goes to the release trash
//! (`Remote::trash_asset_at`), and a run's asset and release deletions are
//! applied or held back together.

use super::assets::{self, AssetSkip};
use super::pass::{Target, redact};
use super::{ReleaseReport, ReleaseSide, ReleaseSkip};
use crate::access::{ExternalMirror, RefDeletionMode, ReleaseSyncState};
use crate::deletion::{DeletionSide, PendingRelease};
use crate::engine::SyncTrigger;
use crate::notice::SyncNotice;
use crate::rate_limit::limited_until;
use crate::release_link::{self, ExternalReleaseLink};
use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::release;
use gitquarry_core::storage::remote::{TrashCause, TrashRefusal};
use gitquarry_forge_clients::{DeleteOutcome, ReleaseApi, RemoteRelease};
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use std::collections::BTreeMap;
use std::fmt::Write;
use tracing::{info, warn};

/// Audit action for a release a mirror run deleted, on either side, with
/// actor `mirror:<id>` (§7.9).
pub const AUDIT_RELEASE_DELETED: &str = "mirror.release.delete";
/// Audit action for a release asset a mirror run deleted, on either side.
pub const AUDIT_RELEASE_ASSET_DELETED: &str = "mirror.release.asset.delete";

pub(super) const DELETE_CONFLICT_TEXT: &str = "deleted on one side and changed on the other since the last sync";
pub(super) const IMMUTABLE_TEXT: &str = "the forge refuses to delete this release (immutable)";
pub(super) const BLOCKED_TEXT: &str = "release deletions held back this run; see the mirror's error";

/// What a release deleted on one side gets.
pub(super) enum Verdict {
    /// Deleted on the side that still has it.
    Delete,
    /// The same deletion under `Confirm`: queued, and deleted once approved.
    Queue,
    /// The surviving side is not the release the link recorded, or holds an
    /// asset the last sync didn't.
    Conflict,
    Leave(ReleaseSkip),
}

/// The surviving side as the pass saw it.
pub(super) struct Survivor<'a> {
    pub(super) digest: &'a str,
    /// For a release that survives on the forge: whether the listing holds it
    /// under the id the link recorded. `None` when it survives here.
    pub(super) same_remote_id: Option<bool>,
    /// For a release that survives here: the forge's copy may be a draft
    /// its listing leaves out. Always false when it survives on the forge.
    pub(super) maybe_hidden_draft: bool,
}

/// Decides a release missing on `deleted_on` with a synced `link`.
///
/// A deletion only travels when the surviving side is exactly what the link
/// recorded: an edit there since the last sync, or a forge release recreated
/// under another id, is a conflict and nothing is deleted. This looks at the
/// release's own fields; the caller turns a deletion into a conflict when the
/// surviving side also holds an asset the link never recorded.
pub(super) fn judge(
    mirror: &ExternalMirror,
    tag: &str,
    deleted_on: ReleaseSide,
    survivor: &Survivor<'_>,
    link: &ExternalReleaseLink,
    prior: Option<&ReleaseSyncState>,
    trigger: SyncTrigger,
) -> Verdict {
    if mirror.deletions == RefDeletionMode::Off || !crate::deletion::in_scope(mirror, &format!("refs/tags/{tag}")) {
        return Verdict::Leave(ReleaseSkip::DeletedOn(deleted_on));
    }
    let (target, recorded, allowed) = match deleted_on {
        ReleaseSide::Local => (ReleaseSide::Remote, &link.remote_digest, mirror.direction.allows_push()),
        ReleaseSide::Remote => (ReleaseSide::Local, &link.local_digest, mirror.direction.allows_pull()),
    };
    if survivor.digest != recorded || survivor.same_remote_id == Some(false) {
        return Verdict::Conflict;
    }
    if !allowed {
        return Verdict::Leave(ReleaseSkip::Direction(target));
    }
    if survivor.maybe_hidden_draft {
        return Verdict::Leave(ReleaseSkip::HiddenDraft);
    }
    // Before the queue: an approved deletion the forge refused would
    // otherwise be asked again every sweep.
    let immutable_before = matches!(prior, Some(ReleaseSyncState::Skipped(text)) if text == IMMUTABLE_TEXT);
    if target == ReleaseSide::Remote && immutable_before && !matches!(trigger, SyncTrigger::Manual) {
        return Verdict::Leave(ReleaseSkip::Immutable);
    }
    match mirror.deletions {
        RefDeletionMode::Confirm => Verdict::Queue,
        _ => Verdict::Delete,
    }
}

/// What an asset deleted on one side gets: [`judge`]'s rules, except that
/// a forge asset can't be a hidden draft.
pub(super) enum AssetVerdict {
    Delete,
    Queue,
    Conflict,
    Leave(AssetSkip),
}

/// Decides an asset missing on `deleted_on` whose link entry is synced.
/// `unchanged`: the surviving side still holds what the entry recorded.
pub(super) fn judge_asset(
    mirror: &ExternalMirror,
    tag: &str,
    deleted_on: ReleaseSide,
    unchanged: bool,
    prior: Option<&ReleaseSyncState>,
    trigger: SyncTrigger,
) -> AssetVerdict {
    if mirror.deletions == RefDeletionMode::Off || !crate::deletion::in_scope(mirror, &format!("refs/tags/{tag}")) {
        return AssetVerdict::Leave(AssetSkip::DeletedOn(deleted_on));
    }
    let (target, allowed) = match deleted_on {
        ReleaseSide::Local => (ReleaseSide::Remote, mirror.direction.allows_push()),
        ReleaseSide::Remote => (ReleaseSide::Local, mirror.direction.allows_pull()),
    };
    if !unchanged {
        return AssetVerdict::Conflict;
    }
    if !allowed {
        return AssetVerdict::Leave(AssetSkip::Direction(target));
    }
    if target == ReleaseSide::Remote && assets::refused_before(prior, trigger) {
        return AssetVerdict::Leave(AssetSkip::Immutable);
    }
    match mirror.deletions {
        RefDeletionMode::Confirm => AssetVerdict::Queue,
        _ => AssetVerdict::Delete,
    }
}

/// What a planned deletion removes.
pub(super) enum Doomed {
    /// The local release, as long as it is still at the etag its digest was
    /// taken from.
    Local { etag: String },
    /// The forge release as the listing it was judged on held it.
    Remote { seen: Box<RemoteRelease> },
    /// A local asset, as long as it still has the sha256 it was judged on.
    LocalAsset { sha256: String },
    /// The forge asset with this id.
    RemoteAsset { id: u64 },
}

impl Doomed {
    fn side(&self) -> ReleaseSide {
        match self {
            Doomed::Local { .. } | Doomed::LocalAsset { .. } => ReleaseSide::Local,
            Doomed::Remote { .. } | Doomed::RemoteAsset { .. } => ReleaseSide::Remote,
        }
    }

    fn precondition(&self) -> String {
        match self {
            Doomed::Local { etag } => etag.clone(),
            Doomed::LocalAsset { sha256 } => sha256.clone(),
            Doomed::Remote { seen } => seen.id.to_string(),
            Doomed::RemoteAsset { id } => id.to_string(),
        }
    }
}

pub(super) struct Candidate {
    pub(super) tag: String,
    /// The asset of the release of `tag` to delete; `None` for the release.
    pub(super) asset: Option<String>,
    pub(super) doomed: Doomed,
    /// [`Doomed`]'s value a queue entry records it by
    /// (`PendingDeletion::precondition`).
    precondition: String,
    /// Judged under `Confirm`: it goes to the queue, and is only applied once
    /// an entry at the same precondition was approved.
    pub(super) queued: bool,
    /// The user who approved its queue entry; `None` for an `Auto` deletion,
    /// which the mirror itself decides.
    pub(super) decided_by: Option<String>,
}

impl Candidate {
    pub(super) fn new(tag: &str, asset: Option<&str>, doomed: Doomed, queued: bool) -> Self {
        Candidate {
            tag: tag.to_string(),
            asset: asset.map(str::to_string),
            precondition: doomed.precondition(),
            doomed,
            queued,
            decided_by: None,
        }
    }

    /// The queue's key for it.
    pub(super) fn pending(&self) -> PendingRelease<'_> {
        PendingRelease {
            side: match self.doomed.side() {
                ReleaseSide::Local => DeletionSide::Local,
                ReleaseSide::Remote => DeletionSide::Remote,
            },
            tag: &self.tag,
            asset: self.asset.as_deref(),
            precondition: &self.precondition,
        }
    }
}

/// The per-asset states of a pass, tag -> name -> state.
pub(super) type AssetStatus = BTreeMap<String, BTreeMap<String, ReleaseSyncState>>;

enum Applied {
    Deleted,
    Immutable,
}

/// The pass-wide inputs of [`apply`].
pub(super) struct Run<'a> {
    pub(super) ctx: &'a AppContext,
    pub(super) resolved: &'a ResolvedRepo,
    pub(super) mirror: &'a ExternalMirror,
    pub(super) api: &'a dyn ReleaseApi,
    /// Deletions the ref phase of the same run already applied; `u32::MAX`
    /// when unknown, which leaves none for releases.
    pub(super) spent: u32,
    /// The release statuses the mirror held before this pass.
    pub(super) prior: &'a BTreeMap<String, ReleaseSyncState>,
    /// The asset statuses the mirror held before this pass.
    pub(super) prior_assets: &'a AssetStatus,
    /// The repo's name, the target its audit entries are recorded under.
    pub(super) repo: &'a str,
    /// Why this pass's listing can't be trusted to delete from: most of
    /// what the mirror linked vanished from it at once.
    pub(super) vanished: Option<Vanished>,
}

/// How many of the releases a mirror linked, and this side still holds, one
/// listing left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Vanished {
    pub(super) vanished: usize,
    pub(super) linked: usize,
}

/// Why a run deletes, and queues, none of the release deletions it found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseDeletionBlock {
    /// The mirror's first run that may delete, which deletes nothing
    /// (`ExternalMirror::deletions_ready`).
    FirstRun,
    /// Most of what the mirror linked is missing from one listing, which a
    /// token that lost access looks like too.
    MassVanish { vanished: usize, linked: usize },
    /// More deletions than the `left` ones the ref phase left of the
    /// mirror's cap.
    Capped { left: u32 },
}

/// Why `count` deletions must all be held back, or `None`: more of them than
/// the cap the ref phase left (`spent` is what it used), or a listing most of
/// the linked releases vanished from. Holds for `Confirm` as for `Auto`, so a
/// listing gone wrong can't flood the queue either.
///
/// Unlike refs, an empty forge listing alone is no circuit breaker:
/// deleting a repo's last release or two is ordinary. The cap alone isn't
/// enough either, since it is per run and a listing that keeps hiding the
/// same releases would empty this side a cap at a time.
pub(super) fn breaker(
    mirror: &ExternalMirror,
    spent: u32,
    vanished: Option<Vanished>,
    count: usize,
) -> Option<ReleaseDeletionBlock> {
    let left = mirror.deletion_cap().saturating_sub(spent);
    match vanished {
        _ if count == 0 => None,
        _ if !mirror.deletions_ready => Some(ReleaseDeletionBlock::FirstRun),
        Some(Vanished { vanished, linked }) => Some(ReleaseDeletionBlock::MassVanish { vanished, linked }),
        None if u32::try_from(count).unwrap_or(u32::MAX) > left => Some(ReleaseDeletionBlock::Capped { left }),
        None => None,
    }
}

fn block_text(block: ReleaseDeletionBlock, candidates: &[Candidate]) -> String {
    let held = held_back(candidates);
    match block {
        ReleaseDeletionBlock::FirstRun => format!(
            "release deletions held back: this is the mirror's first sync since this server was upgraded or its \
             deletions were turned on, and it deletes nothing; the next one may. Held back: {held}"
        ),
        ReleaseDeletionBlock::MassVanish { vanished, linked } => format!(
            "release deletions blocked: {vanished} of the {linked} releases this mirror linked are missing from \
             the forge's listing at once, which a token that lost access or a forge answering an empty list \
             also looks like; nothing was deleted. Check the mirror's token, or delete them by hand if they are \
             really gone. Held back: {held}"
        ),
        ReleaseDeletionBlock::Capped { left } => format!(
            "release deletions blocked: {} release(s) to delete is over the {left} left of this mirror's cap this \
             run; nothing was deleted. Raise max_deletions_per_run or delete them by hand. Held back: {held}",
            candidates.len()
        ),
    }
}

/// Marks every one of `candidates` held back by `block`, audited when
/// the block starts or its candidates change rather than once per sweep.
pub(super) async fn hold_back(
    run: &Run<'_>,
    candidates: Vec<Candidate>,
    block: ReleaseDeletionBlock,
    report: &mut ReleaseReport,
    status: &mut BTreeMap<String, ReleaseSyncState>,
    asset_status: &mut AssetStatus,
) {
    let (ctx, mirror) = (run.ctx, run.mirror);
    let message = block_text(block, &candidates);
    let releases = candidates
        .iter()
        .map(|c| match &c.asset {
            None => c.tag.clone(),
            Some(asset) => format!("{} {asset}", c.tag),
        })
        .collect();
    let notice = match block {
        ReleaseDeletionBlock::FirstRun => SyncNotice::ReleaseDeletionsFirstRun { releases },
        ReleaseDeletionBlock::MassVanish { vanished, linked } => SyncNotice::ReleaseDeletionsVanished {
            vanished,
            linked,
            releases,
        },
        ReleaseDeletionBlock::Capped { left } => SyncNotice::ReleaseDeletionsCapped { left, releases },
    };
    let blocked = ReleaseSyncState::Skipped(BLOCKED_TEXT.to_string());
    let prior = |c: &Candidate| match &c.asset {
        None => run.prior.get(&c.tag),
        Some(name) => run.prior_assets.get(&c.tag).and_then(|assets| assets.get(name)),
    };
    if candidates.iter().any(|c| prior(c) != Some(&blocked)) {
        gitquarry_core::storage::audit::record(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &format!("mirror:{}", mirror.id),
            crate::deletion::AUDIT_DELETION_BLOCKED,
            run.repo,
            Some(format!("{}: {message}", mirror.id)),
        )
        .await;
    }
    warn!(repo = %run.resolved.uid, mirror = %mirror.id, %message, "release deletions blocked");
    for candidate in candidates {
        match candidate.asset {
            None => {
                status.insert(candidate.tag.clone(), blocked.clone());
                report.skipped.push((candidate.tag, ReleaseSkip::DeletionBlocked));
            }
            Some(name) => {
                asset_status
                    .entry(candidate.tag.clone())
                    .or_default()
                    .insert(name.clone(), blocked.clone());
                report
                    .assets_skipped
                    .push((candidate.tag, name, AssetSkip::DeletionBlocked));
            }
        }
    }
    report.deletions_blocked = Some(message);
    report.deletions_notice = Some(notice);
}

/// Applies `candidates` all or none, like the ref phase: a [`breaker`]
/// holds every one back. Each is deleted as the user who approved it, or as
/// the mirror.
pub(super) async fn apply(
    run: &Run<'_>,
    candidates: Vec<Candidate>,
    report: &mut ReleaseReport,
    status: &mut BTreeMap<String, ReleaseSyncState>,
    asset_status: &mut AssetStatus,
) {
    if candidates.is_empty() {
        return;
    }
    let (ctx, mirror) = (run.ctx, run.mirror);
    let mirror_actor = format!("mirror:{}", mirror.id);
    if let Some(block) = breaker(mirror, run.spent, run.vanished, candidates.len()) {
        hold_back(run, candidates, block, report, status, asset_status).await;
        return;
    }

    let now = unix_secs();
    for candidate in candidates {
        let target = Target {
            ctx,
            resolved: run.resolved,
            mirror,
            api: run.api,
            tag: &candidate.tag,
        };
        let actor = candidate.decided_by.as_deref().unwrap_or(&mirror_actor);
        if let Some(name) = &candidate.asset {
            let side = candidate.doomed.side();
            let mut set = |state: Option<ReleaseSyncState>| {
                let assets = asset_status.entry(candidate.tag.clone()).or_default();
                match state {
                    Some(state) => assets.insert(name.clone(), state),
                    None => assets.remove(name),
                };
                if assets.is_empty() {
                    asset_status.remove(&candidate.tag);
                }
            };
            match target.delete_asset(name, &candidate.doomed, actor, run.repo).await {
                Ok(Applied::Deleted) => {
                    set(None);
                    spend(run, &candidate).await;
                    report.assets_deleted.push((candidate.tag.clone(), name.clone(), side));
                }
                Ok(Applied::Immutable) => {
                    set(Some(ReleaseSyncState::Skipped(assets::IMMUTABLE_TEXT.to_string())));
                    report
                        .assets_skipped
                        .push((candidate.tag.clone(), name.clone(), AssetSkip::Immutable));
                }
                Err(e) => {
                    if let Some(postponed) = limited_until(&e) {
                        report.postponed = Some(postponed);
                        break;
                    }
                    let error = redact(mirror, &e);
                    warn!(repo = %target.resolved.uid, mirror = %mirror.id, tag = %candidate.tag, asset = %name, %error, "release asset deletion failed");
                    target.record_asset_failure(name, &error, now).await;
                    set(Some(ReleaseSyncState::Error(error.clone())));
                    report
                        .errors
                        .push((candidate.tag.clone(), format!("asset {name}: {error}")));
                }
            }
            continue;
        }
        match target.delete(&candidate.doomed, actor, run.repo).await {
            Ok(Applied::Deleted) => {
                spend(run, &candidate).await;
                status.remove(&candidate.tag);
                asset_status.remove(&candidate.tag);
                report.deleted.push((candidate.tag, candidate.doomed.side()));
            }
            Ok(Applied::Immutable) => {
                status.insert(
                    candidate.tag.clone(),
                    ReleaseSyncState::Skipped(IMMUTABLE_TEXT.to_string()),
                );
                report.skipped.push((candidate.tag, ReleaseSkip::Immutable));
            }
            Err(e) => {
                if let Some(postponed) = limited_until(&e) {
                    report.postponed = Some(postponed);
                    break;
                }
                let error = redact(mirror, &e);
                warn!(repo = %target.resolved.uid, mirror = %mirror.id, tag = %candidate.tag, %error, "release deletion failed");
                target.record_failure(&error, now).await;
                status.insert(candidate.tag.clone(), ReleaseSyncState::Error(error.clone()));
                report.errors.push((candidate.tag, error));
            }
        }
    }
    if !report.deleted.is_empty() {
        info!(
            repo = %run.resolved.uid,
            mirror = %mirror.id,
            deleted = report.deleted.len(),
            "releases deleted"
        );
    }
}

/// Removes the queue entry of an approved deletion that landed. Logged, not
/// returned: the deletion did land, and the next pass drops an entry whose
/// release is gone from both sides.
async fn spend(run: &Run<'_>, candidate: &Candidate) {
    if candidate.decided_by.is_none() {
        return;
    }
    let (ctx, uid, mirror) = (run.ctx, &run.resolved.uid, run.mirror);
    if let Err(e) = crate::deletion::remove_release_entry(ctx, uid, &mirror.id, candidate.pending()).await {
        warn!(repo = %uid, mirror = %mirror.id, tag = %candidate.tag, error = %without_contents(&e), "deleted, but couldn't clear its queue entry");
    }
}

fn held_back(candidates: &[Candidate]) -> String {
    let mut list = String::new();
    for (i, c) in candidates.iter().enumerate() {
        let separator = if i == 0 { "" } else { ", " };
        let side = match c.doomed.side() {
            ReleaseSide::Local => "local",
            ReleaseSide::Remote => "remote",
        };
        let _ = match &c.asset {
            None => write!(list, "{separator}{side} {}", c.tag),
            Some(name) => write!(list, "{separator}{side} {} asset {name}", c.tag),
        };
    }
    list
}

/// Same fields and same assets, whatever order the forge lists them in.
fn same_release(a: &RemoteRelease, b: &RemoteRelease) -> bool {
    a.fields == b.fields
        && a.links == b.links
        && a.assets.len() == b.assets.len()
        && a.assets.iter().all(|asset| b.assets.contains(asset))
}

impl Target<'_> {
    /// The mirror even when a user approved the deletion and is its actor:
    /// the retention that purges the record later is this mirror's.
    fn trash_origin(&self) -> String {
        format!("mirror:{}", self.mirror.id)
    }

    async fn delete(&self, doomed: &Doomed, actor: &str, repo: &str) -> Result<Applied> {
        let tag = self.tag;
        let detail = match doomed {
            Doomed::Local { etag } => {
                let reason = format!("deleted on the forge of mirror {}", self.mirror.id);
                let cause = TrashCause {
                    deleted_by: actor,
                    reason: &reason,
                    origin: &self.trash_origin(),
                };
                // At the etag the deletion was judged on, so a local edit
                // since the plan is never what goes to the trash.
                let id = match self.resolved.remote.trash_release_at(tag, etag, cause).await {
                    Ok(id) => id,
                    Err(e)
                        if matches!(
                            e.downcast_ref::<TrashRefusal>(),
                            Some(TrashRefusal::Changed { .. } | TrashRefusal::NoRelease { .. })
                        ) =>
                    {
                        bail!("the release {tag} changed here during the sync; retried on the next pass")
                    }
                    Err(e) => return Err(e),
                };
                format!("{}: release {tag} on local, to the trash as {id}", self.mirror.id)
            }
            Doomed::Remote { seen } => {
                let id = seen.id;
                // The forge keeps no trash and its deletion takes no
                // precondition: an edit or an upload since the listing would
                // go with the release unseen. What is left is the window
                // between this read and the deletion.
                if let Some(now) = self.api.get_release(id).await?
                    && !same_release(&now, seen)
                {
                    bail!("the release {tag} changed on the forge during the sync; retried on the next pass");
                }
                match self.api.delete_release(id).await? {
                    DeleteOutcome::Deleted => format!("{}: release {tag} on remote, forge id {id}", self.mirror.id),
                    DeleteOutcome::Gone => {
                        format!(
                            "{}: release {tag} on remote, forge id {id}, already gone",
                            self.mirror.id
                        )
                    }
                    DeleteOutcome::Immutable => return Ok(Applied::Immutable),
                }
            }
            Doomed::LocalAsset { .. } | Doomed::RemoteAsset { .. } => {
                bail!("release {tag}: an asset deletion is not a release deletion")
            }
        };
        gitquarry_core::storage::audit::record(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            actor,
            AUDIT_RELEASE_DELETED,
            repo,
            Some(detail),
        )
        .await;
        // Gone from both sides now: the link describes nothing any more.
        release_link::delete_release_link(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            &self.resolved.uid,
            &self.mirror.id,
            tag,
        )
        .await?;
        Ok(Applied::Deleted)
    }

    async fn delete_asset(&self, name: &str, doomed: &Doomed, actor: &str, repo: &str) -> Result<Applied> {
        let tag = self.tag;
        let detail = match doomed {
            Doomed::LocalAsset { sha256 } => {
                // At the content the deletion was judged on, so an asset
                // replaced here since the plan is never what goes to the
                // trash; `trash_asset_at` closes the window between this read
                // and the trash's CAS.
                let current = release::find_asset(self.resolved, tag, name, gitquarry_i18n::Locale::DEFAULT).await?;
                if current.sha256.to_ascii_lowercase() != *sha256 {
                    bail!("the asset {name} changed here during the sync; retried on the next pass");
                }
                let reason = format!("deleted on the forge of mirror {}", self.mirror.id);
                let cause = TrashCause {
                    deleted_by: actor,
                    reason: &reason,
                    origin: &self.trash_origin(),
                };
                let id = self.resolved.remote.trash_asset_at(tag, name, sha256, cause).await?;
                format!(
                    "{}: release {tag} asset {name} on local, to the trash as {id}",
                    self.mirror.id
                )
            }
            Doomed::RemoteAsset { id } => match self.api.delete_asset(*id).await? {
                DeleteOutcome::Deleted => {
                    format!(
                        "{}: release {tag} asset {name} on remote, forge id {id}",
                        self.mirror.id
                    )
                }
                DeleteOutcome::Gone => format!(
                    "{}: release {tag} asset {name} on remote, forge id {id}, already gone",
                    self.mirror.id
                ),
                DeleteOutcome::Immutable => return Ok(Applied::Immutable),
            },
            Doomed::Local { .. } | Doomed::Remote { .. } => {
                bail!("release {tag}: a release deletion is not an asset deletion")
            }
        };
        gitquarry_core::storage::audit::record(
            self.ctx.backend().as_ref(),
            &self.ctx.cipher,
            actor,
            AUDIT_RELEASE_ASSET_DELETED,
            repo,
            Some(detail),
        )
        .await;
        self.put_asset_entry(name, None).await?;
        Ok(Applied::Deleted)
    }
}
