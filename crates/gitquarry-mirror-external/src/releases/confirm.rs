//! The release pass's side of the deletion queue (§9.5, #523): what `judge`
//! sent to the queue is recorded there, and only what a user approved at the
//! same precondition goes on to `delete::apply`, as that user.

use super::assets::{self, AssetSkip};
use super::delete::{self, AssetStatus, Candidate, Run};
use super::pass::skip_text;
use super::{ReleaseReport, ReleaseSkip};
use crate::access::{RefDeletionMode, ReleaseSyncState};
use crate::deletion::{
    AUDIT_DELETION_PENDING, MAX_QUEUED_RELEASE_DELETIONS, PendingDeletion, PendingStatus, sync_release_queue,
};
use crate::notice::SyncNotice;
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};

/// How far one pass got, so the queue drops only entries whose release or
/// asset it judged and found no deletion for.
#[derive(Default)]
pub(super) struct Reached {
    /// Every tag of the pass: a release on either side or linked.
    pub(super) tags: BTreeSet<String>,
    /// Tags whose release was judged.
    pub(super) judged: BTreeSet<String>,
    /// Judged tags whose assets were not: the release is on both sides but
    /// its asset sync didn't run, whatever the reason.
    pub(super) assets_unjudged: BTreeSet<String>,
}

impl Reached {
    fn settled(&self, entry: &PendingDeletion) -> bool {
        if !self.tags.contains(&entry.tag) {
            return true;
        }
        self.judged.contains(&entry.tag) && (entry.asset.is_none() || !self.assets_unjudged.contains(&entry.tag))
    }
}

/// Records this pass's deletions in the queue and returns the ones to apply
/// now: under `Confirm` those a user approved at the same precondition, each
/// carrying its approver; under `Auto` all but those a user discarded. The
/// rest are reported as waiting, discarded, or held back.
///
/// A [`delete::breaker`] that trips under `Confirm` holds every deletion
/// back and leaves the queue as it is, as a blocked ref plan does.
///
/// # Errors
///
/// The queue can't be read or written; nothing is deleted then.
pub(super) async fn settle(
    run: &Run<'_>,
    candidates: Vec<Candidate>,
    reached: &Reached,
    report: &mut ReleaseReport,
    status: &mut BTreeMap<String, ReleaseSyncState>,
    asset_status: &mut AssetStatus,
) -> Result<Vec<Candidate>> {
    let (ctx, mirror) = (run.ctx, run.mirror);
    let confirm = mirror.deletions == RefDeletionMode::Confirm;
    if confirm && let Some(block) = delete::breaker(mirror, run.spent, run.vanished, candidates.len()) {
        delete::hold_back(run, candidates, block, report, status, asset_status).await;
        return Ok(Vec::new());
    }
    let wanted: Vec<_> = candidates.iter().map(Candidate::pending).collect();
    let queue = sync_release_queue(ctx, &run.resolved.uid, &mirror.id, &wanted, confirm, &|entry| {
        reached.settled(entry)
    })
    .await?;
    let actor = format!("mirror:{}", mirror.id);
    for entry in &queue.queued {
        let Some(target) = entry.release_target() else {
            continue;
        };
        gitquarry_core::storage::audit::record(
            ctx.backend().as_ref(),
            &ctx.cipher,
            &actor,
            AUDIT_DELETION_PENDING,
            run.repo,
            Some(format!(
                "{}: {} {} at {}",
                mirror.id,
                target.side.as_str(),
                target.describe(),
                target.precondition
            )),
        )
        .await;
    }
    if queue.full > 0 {
        report.deletions_blocked = Some(format!(
            "release deletions blocked: this mirror's queue holds {MAX_QUEUED_RELEASE_DELETIONS} entries already, so \
             {} deletion(s) were not queued; approve or discard queued ones",
            queue.full
        ));
        report.deletions_notice = Some(SyncNotice::ReleaseQueueFull { not_queued: queue.full });
    }

    let mut apply = Vec::with_capacity(candidates.len());
    for mut candidate in candidates {
        let entry = queue.entries.iter().find(|e| candidate.pending().is(e));
        let skip = match (entry.map(|e| e.status), candidate.queued) {
            (Some(PendingStatus::Cancelled), _) => Some((ReleaseSkip::DeletionCancelled, AssetSkip::DeletionCancelled)),
            (Some(PendingStatus::Approved), true) => {
                candidate.decided_by = Some(
                    entry
                        .and_then(|e| e.decided_by.clone())
                        .unwrap_or_else(|| actor.clone()),
                );
                None
            }
            (_, false) => None,
            (Some(_), true) => Some((ReleaseSkip::DeletionNeedsConfirm, AssetSkip::DeletionNeedsConfirm)),
            (None, true) => Some((ReleaseSkip::DeletionBlocked, AssetSkip::DeletionBlocked)),
        };
        let Some((release_skip, asset_skip)) = skip else {
            apply.push(candidate);
            continue;
        };
        match candidate.asset {
            None => {
                status.insert(
                    candidate.tag.clone(),
                    ReleaseSyncState::Skipped(skip_text(release_skip).to_string()),
                );
                report.skipped.push((candidate.tag, release_skip));
            }
            Some(name) => {
                asset_status.entry(candidate.tag.clone()).or_default().insert(
                    name.clone(),
                    ReleaseSyncState::Skipped(assets::skip_text(asset_skip).to_string()),
                );
                report.assets_skipped.push((candidate.tag, name, asset_skip));
            }
        }
    }
    Ok(apply)
}
