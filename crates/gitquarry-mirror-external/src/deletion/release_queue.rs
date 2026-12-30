//! The release half of the `Confirm` queue (§9.5, #523): a release or an
//! asset deleted on one side waits here for a user like a ref does, and a
//! later release pass applies an approved one against the precondition it
//! was judged on (`releases::delete`).
//!
//! Entries share the ref queue's collection under names of their own,
//! `release-<side>-<hex tag>` and `asset-<side>-<hex tag>-<hex name>`. Ref
//! entries are `local-`/`remote-`/`applied-` and hex never holds a `-`, so a
//! tag and the release on it, or a release and one of its assets, never
//! share an entry.

use super::pending::{self, PendingDeletion, PendingKind, PendingStatus};
use super::plan::{DeletionClass, DeletionSide};
use crate::access::ExternalMirror;
use anyhow::Result;
use gitquarry_core::app::AppContext;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::uid::Uid;
use std::collections::BTreeSet;

/// Most release entries one mirror's queue holds. A deletion found with the
/// queue full is held back, not queued, until entries are decided or
/// dropped; the per-run deletion cap bounds how many a run adds besides.
pub const MAX_QUEUED_RELEASE_DELETIONS: usize = 500;

const RELEASE_PREFIX: &str = "release-";
const ASSET_PREFIX: &str = "asset-";

/// Names one queued release or asset deletion the way the user saw it.
#[derive(Debug, Clone, Copy)]
pub struct PendingRelease<'a> {
    /// The side the deletion is applied to: the one that still has it.
    pub side: DeletionSide,
    pub tag: &'a str,
    /// The asset's file name; `None` for the whole release.
    pub asset: Option<&'a str>,
    /// See [`PendingDeletion::precondition`].
    pub precondition: &'a str,
}

impl PendingRelease<'_> {
    fn name(&self) -> String {
        let mut name = String::with_capacity(16 + self.tag.len() * 2);
        name.push_str(match self.asset {
            None => RELEASE_PREFIX,
            Some(_) => ASSET_PREFIX,
        });
        name.push_str(self.side.as_str());
        name.push('-');
        pending::push_hex(&mut name, self.tag);
        if let Some(asset) = self.asset {
            name.push('-');
            pending::push_hex(&mut name, asset);
        }
        name
    }

    /// Whether `entry` is this deletion, at this precondition.
    pub(crate) fn is(&self, entry: &PendingDeletion) -> bool {
        self.same_target(entry) && entry.precondition == self.precondition
    }

    /// The same release or asset on the same side, whatever its precondition.
    fn same_target(&self, entry: &PendingDeletion) -> bool {
        entry.kind == PendingKind::Release
            && entry.side == self.side
            && entry.tag == self.tag
            && entry.asset.as_deref() == self.asset
    }

    fn queued(&self, mirror: &ExternalMirror) -> PendingDeletion {
        PendingDeletion {
            side: self.side,
            class: match self.asset {
                None => DeletionClass::Release,
                Some(_) => DeletionClass::Asset,
            },
            created_at: pending::now(),
            status: PendingStatus::Pending,
            kind: PendingKind::Release,
            tag: self.tag.to_string(),
            asset: self.asset.map(str::to_string),
            precondition: self.precondition.to_string(),
            remote_generation: mirror.remote_generation.clone(),
            ..PendingDeletion::default()
        }
    }

    /// `release <tag>` or `release <tag> asset <name>`, for audit details.
    pub fn describe(&self) -> String {
        match self.asset {
            None => format!("release {}", self.tag),
            Some(asset) => format!("release {} asset {asset}", self.tag),
        }
    }
}

impl PendingDeletion {
    /// The release or asset this entry deletes; `None` for a ref entry.
    pub fn release_target(&self) -> Option<PendingRelease<'_>> {
        (self.kind == PendingKind::Release).then(|| PendingRelease {
            side: self.side,
            tag: &self.tag,
            asset: self.asset.as_deref(),
            precondition: &self.precondition,
        })
    }
}

/// Approves one queued release or asset deletion as `actor`, so a later
/// release pass applies it while the release is still at the entry's
/// precondition. Approving an approved entry again is a no-op. Audited as
/// [`super::AUDIT_DELETION_APPROVED`] against `repo`.
///
/// # Errors
///
/// [`super::DecisionRefused`] when the repo is archived, when there is no such
/// entry, when it was queued again at another precondition
/// ([`super::DecisionRefused::ReleaseChanged`]), or when it was cancelled; a
/// bucket error.
pub async fn approve_release(
    ctx: &AppContext,
    uid: &Uid,
    repo: &str,
    mirror_id: &str,
    entry: PendingRelease<'_>,
    actor: &str,
) -> Result<()> {
    decide(ctx, uid, repo, mirror_id, entry, actor, PendingStatus::Approved).await
}

/// Cancels one queued release or asset deletion, pending or approved, as
/// `actor`: nothing is deleted for it until the release changes and is
/// queued again. Audited as [`super::AUDIT_DELETION_CANCELLED`].
///
/// # Errors
///
/// [`super::DecisionRefused`] when there is no such entry or it was queued again at
/// another precondition; a bucket error.
pub async fn cancel_release(
    ctx: &AppContext,
    uid: &Uid,
    repo: &str,
    mirror_id: &str,
    entry: PendingRelease<'_>,
    actor: &str,
) -> Result<()> {
    decide(ctx, uid, repo, mirror_id, entry, actor, PendingStatus::Cancelled).await
}

async fn decide(
    ctx: &AppContext,
    uid: &Uid,
    repo: &str,
    mirror_id: &str,
    entry: PendingRelease<'_>,
    actor: &str,
    to: PendingStatus,
) -> Result<()> {
    // The name alone tells side, tag and asset apart (see the module's doc).
    let decision = pending::Decision {
        name: entry.name(),
        kind: PendingKind::Release,
        expected: entry.precondition,
        detail: format!(
            "mirror {mirror_id}: {} {} at {}",
            entry.side.as_str(),
            entry.describe(),
            entry.precondition
        ),
        actor,
        to,
    };
    pending::decide_entry(ctx, uid, repo, mirror_id, decision).await
}

/// The release entries of the queue once [`sync_release_queue`] is done.
#[derive(Debug, Default)]
pub(crate) struct ReleaseQueue {
    /// Every release entry the queue holds now, whatever its status.
    pub(crate) entries: Vec<PendingDeletion>,
    /// Newly queued, or queued again at another precondition; the caller
    /// audits these.
    pub(crate) queued: Vec<PendingDeletion>,
    /// Wanted entries left out because the queue holds
    /// [`MAX_QUEUED_RELEASE_DELETIONS`] already.
    pub(crate) full: usize,
}

/// Brings the release entries of the queue in line with one release pass,
/// the way `record_pending` does for refs:
///
/// - a `wanted` deletion already queued at the same precondition keeps its
///   entry and status, so a decision survives the next pass;
/// - one queued at another precondition is queued afresh when `queue_new`
///   (`Confirm`), dropped otherwise: what was decided was about other content;
/// - new ones are queued only when `queue_new`, up to
///   [`MAX_QUEUED_RELEASE_DELETIONS`];
/// - an entry nothing wants is dropped only when `settled` says the pass
///   judged its release or asset and found no such deletion. One the pass
///   didn't reach (backing off, a failure before its assets) is kept;
/// - an entry for another remote ([`PendingDeletion::remote_generation`]) is
///   never kept: it is queued afresh when wanted here too, dropped otherwise.
///
/// A concurrent write to one entry (a user deciding it meanwhile) leaves
/// that entry to the next pass.
pub(crate) async fn sync_release_queue(
    ctx: &AppContext,
    uid: &Uid,
    mirror: &ExternalMirror,
    wanted: &[PendingRelease<'_>],
    queue_new: bool,
    settled: &(dyn Fn(&PendingDeletion) -> bool + Sync),
) -> Result<ReleaseQueue> {
    let backend = ctx.latest_backend();
    let collection = pending::pending_collection(uid, &mirror.id);
    let mut queue = ReleaseQueue::default();
    let mut present = BTreeSet::new();
    for name in collection.list_names(backend.as_ref()).await? {
        if !name.starts_with(RELEASE_PREFIX) && !name.starts_with(ASSET_PREFIX) {
            continue;
        }
        let (entry, etag) = collection
            .get::<PendingDeletion>(backend.as_ref(), &ctx.cipher, &name)
            .await?;
        let (Some(entry), Some(etag)) = (entry, etag) else {
            continue;
        };
        if entry.kind != PendingKind::Release || entry.status.is_record() {
            continue;
        }
        let same_remote = entry.remote_generation == mirror.remote_generation;
        match wanted.iter().find(|w| w.same_target(&entry)) {
            Some(w) if same_remote && w.precondition == entry.precondition => {
                present.insert(name);
                queue.entries.push(entry);
            }
            Some(w) if queue_new => {
                present.insert(name.clone());
                let fresh = w.queued(mirror);
                match collection
                    .put(backend.as_ref(), &ctx.cipher, &name, &fresh, Some(&etag))
                    .await?
                {
                    Cas::Ok => {
                        queue.queued.push(fresh.clone());
                        queue.entries.push(fresh);
                    }
                    Cas::Conflict => {}
                }
            }
            Some(_) => {
                collection.delete(backend.as_ref(), &ctx.cipher, &name).await?;
            }
            None if !same_remote || settled(&entry) => {
                collection.delete(backend.as_ref(), &ctx.cipher, &name).await?;
            }
            None => {
                present.insert(name);
                queue.entries.push(entry);
            }
        }
    }
    if queue_new {
        for w in wanted {
            let name = w.name();
            if present.contains(&name) {
                continue;
            }
            if queue.entries.len() >= MAX_QUEUED_RELEASE_DELETIONS {
                queue.full += 1;
                continue;
            }
            let entry = w.queued(mirror);
            if let Cas::Ok = collection
                .put(backend.as_ref(), &ctx.cipher, &name, &entry, None)
                .await?
            {
                queue.queued.push(entry.clone());
                queue.entries.push(entry);
            }
        }
    }
    Ok(queue)
}

/// Removes the entry of a release or asset deletion just applied: its
/// approval is spent, and the release trash holds what restores it.
pub(crate) async fn remove_release_entry(
    ctx: &AppContext,
    uid: &Uid,
    mirror_id: &str,
    entry: PendingRelease<'_>,
) -> Result<()> {
    let collection = pending::pending_collection(uid, mirror_id);
    collection
        .delete(ctx.backend().as_ref(), &ctx.cipher, &entry.name())
        .await?;
    Ok(())
}
