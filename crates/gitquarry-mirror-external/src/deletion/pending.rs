//! The `Confirm` queue: deletions a mirror run found and a user has to
//! approve before a later run applies them (§7.3 of
//! `docs/external-mirror-concept.md`).
//!
//! One object per `(side, ref)` under
//! `repos/<uid>/mirrors/<id>/pending-deletions`, hand-built for the same
//! reason as `access::mr_links_collection`: the path needs the repo's `Uid`
//! and the mirror's id at runtime.

use super::plan::{DeletionCandidate, DeletionClass, DeletionDecision, DeletionPlan, DeletionSide};
use anyhow::{Result, bail};
use gitquarry_core::app::AppContext;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Cas, REPOS_PREFIX};
use s3db::Collection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// Audit action for a deletion entering the queue. Recorded by the run that
/// queues it, with actor `mirror:<id>` (#258, #260).
pub const AUDIT_DELETION_PENDING: &str = "mirror.deletion.pending";
/// Audit action for a user approving a queued deletion.
pub const AUDIT_DELETION_APPROVED: &str = "mirror.deletion.approved";
/// Audit action for a user cancelling a queued deletion.
pub const AUDIT_DELETION_CANCELLED: &str = "mirror.deletion.cancelled";

/// Same bound as the other CAS loops of this crate (`access::UPDATE_MAX_RETRIES`).
const DECIDE_MAX_RETRIES: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PendingStatus {
    #[default]
    Pending,
    /// A later run applies it, with a lease on `expected_sha`.
    Approved,
    /// Kept, so re-planning the same deletion at the same sha doesn't queue
    /// it again; a new sha queues it afresh.
    Cancelled,
}

/// One queued deletion.
///
/// The record of who decided what and at which sha, which is also what a
/// later restore of a deleted ref (#286) recreates it from: `expected_sha` is
/// the `last_synced` sha at planning time, and an approval only ever counts
/// for that sha.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PendingDeletion {
    #[serde(default)]
    pub ref_name: String,
    #[serde(default)]
    pub side: DeletionSide,
    #[serde(default)]
    pub expected_sha: String,
    #[serde(default)]
    pub class: DeletionClass,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub status: PendingStatus,
    /// The user who approved or cancelled it; `None` while pending.
    #[serde(default)]
    pub decided_by: Option<String>,
    #[serde(default)]
    pub decided_at: Option<String>,
}

impl PendingDeletion {
    fn queued(candidate: &DeletionCandidate) -> Self {
        PendingDeletion {
            ref_name: candidate.ref_name.clone(),
            side: candidate.side,
            expected_sha: candidate.expected_sha.clone(),
            class: candidate.class,
            created_at: now(),
            status: PendingStatus::Pending,
            decided_by: None,
            decided_at: None,
        }
    }
}

/// Names one queued deletion the way the user saw it: an approval or a
/// cancellation names the sha too, so it can never land on an entry that was
/// re-planned at another sha in between.
#[derive(Debug, Clone, Copy)]
pub struct PendingRef<'a> {
    pub side: DeletionSide,
    pub ref_name: &'a str,
    pub expected_sha: &'a str,
}

/// Why [`approve`] or [`cancel`] changed nothing.
#[derive(Debug, PartialEq)]
pub enum DecisionRefused {
    /// No queued deletion for that side and ref: never queued, or dropped by
    /// a later run because it is no longer a deletion.
    NotFound,
    /// The entry was re-planned at another sha since the user saw it.
    ShaChanged,
    /// Approving an entry a user already cancelled.
    Cancelled,
}

impl std::fmt::Display for DecisionRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DecisionRefused::NotFound => "no such pending deletion",
            DecisionRefused::ShaChanged => "the ref changed since this deletion was planned; review it again",
            DecisionRefused::Cancelled => "this deletion was cancelled",
        })
    }
}

impl std::error::Error for DecisionRefused {}

/// What [`record_pending`] changed in the queue.
#[derive(Debug, Default)]
pub struct QueueUpdate {
    /// Newly queued, or queued again because the sha changed. The caller
    /// audits these as [`AUDIT_DELETION_PENDING`].
    pub queued: Vec<DeletionCandidate>,
    /// Entries removed because the plan no longer has them at that sha.
    pub dropped: Vec<PendingDeletion>,
}

fn pending_collection(uid: &Uid, mirror_id: &str) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/mirrors/{mirror_id}/pending-deletions"))
}

/// The ref name is hex-encoded: it carries `/` and characters an object key
/// segment can't, and hex keeps one entry per ref without any escaping
/// rules to get wrong (decision #278, point 6, does the same for release
/// links).
fn entry_name(side: DeletionSide, ref_name: &str) -> String {
    let mut name = String::with_capacity(side.as_str().len() + 1 + ref_name.len() * 2);
    name.push_str(side.as_str());
    name.push('-');
    for byte in ref_name.bytes() {
        let _ = write!(name, "{byte:02x}");
    }
    name
}

fn now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    gitquarry_core::storage::audit::format_unix_secs(secs)
}

/// Every queued deletion of one mirror, whatever its status, in ref order.
pub async fn list_pending(ctx: &AppContext, uid: &Uid, mirror_id: &str) -> Result<Vec<PendingDeletion>> {
    let collection = pending_collection(uid, mirror_id);
    let names = collection.list_names(ctx.backend().as_ref()).await?;
    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        if let (Some(entry), _) = collection
            .get::<PendingDeletion>(ctx.backend().as_ref(), &ctx.cipher, &name)
            .await?
        {
            entries.push(entry);
        }
    }
    entries.sort_by(|a, b| a.ref_name.cmp(&b.ref_name).then(a.side.as_str().cmp(b.side.as_str())));
    Ok(entries)
}

/// Brings the queue in line with `plan`, so that it holds exactly the
/// plan's candidates. Idempotent: the same plan twice writes nothing the
/// second time.
///
/// - A candidate already queued at the same sha keeps its entry and status,
///   so an approval or a cancellation survives re-planning.
/// - A candidate queued at another sha gets a fresh pending entry: whatever
///   was decided was decided about another commit.
/// - An entry that isn't a candidate any more (the ref came back, or moved,
///   or deletions were turned off) is removed.
/// - New candidates are queued only when the plan's decision is
///   [`DeletionDecision::Queue`]; an `Auto` plan applies them instead.
/// - A [`DeletionDecision::Blocked`] plan changes nothing: a breaker that
///   tripped says the run can't be trusted to tell what was deleted, so
///   neither can it tell what wasn't.
///
/// A concurrent write to one entry (a user deciding it meanwhile) leaves that
/// entry to the next run.
pub async fn record_pending(ctx: &AppContext, uid: &Uid, mirror_id: &str, plan: &DeletionPlan) -> Result<QueueUpdate> {
    let mut update = QueueUpdate::default();
    if matches!(plan.decision, DeletionDecision::Blocked(_)) {
        return Ok(update);
    }
    let queue_new = plan.decision == DeletionDecision::Queue;
    let backend = ctx.backend();
    let collection = pending_collection(uid, mirror_id);
    let wanted: BTreeMap<String, &DeletionCandidate> = plan
        .candidates
        .iter()
        .map(|c| (entry_name(c.side, &c.ref_name), c))
        .collect();
    let mut present = BTreeSet::new();
    for name in collection.list_names(backend.as_ref()).await? {
        let (entry, etag) = collection
            .get::<PendingDeletion>(backend.as_ref(), &ctx.cipher, &name)
            .await?;
        let (Some(entry), Some(etag)) = (entry, etag) else {
            continue;
        };
        match wanted.get(&name) {
            Some(candidate) if candidate.expected_sha == entry.expected_sha => {
                present.insert(name);
            }
            Some(candidate) if queue_new => {
                present.insert(name.clone());
                let fresh = PendingDeletion::queued(candidate);
                let cas = collection
                    .put(backend.as_ref(), &ctx.cipher, &name, &fresh, Some(&etag))
                    .await?;
                if matches!(cas, Cas::Ok) {
                    update.queued.push((*candidate).clone());
                }
            }
            _ => {
                collection.delete(backend.as_ref(), &ctx.cipher, &name).await?;
                update.dropped.push(entry);
            }
        }
    }
    if queue_new {
        for (name, candidate) in wanted {
            if present.contains(&name) {
                continue;
            }
            let entry = PendingDeletion::queued(candidate);
            let cas = collection
                .put(backend.as_ref(), &ctx.cipher, &name, &entry, None)
                .await?;
            if matches!(cas, Cas::Ok) {
                update.queued.push(candidate.clone());
            }
        }
    }
    Ok(update)
}

/// Approves one queued deletion as `actor`, so a later run applies it with
/// a lease on `entry.expected_sha`. Approving an approved entry again is a
/// no-op. Audited as [`AUDIT_DELETION_APPROVED`] against `repo` (the repo's
/// name, the target the settings tab audits under).
///
/// # Errors
///
/// [`DecisionRefused`] when there is no such entry, when it was re-planned
/// at another sha, or when it was cancelled; a bucket error.
pub async fn approve(
    ctx: &AppContext,
    uid: &Uid,
    repo: &str,
    mirror_id: &str,
    entry: PendingRef<'_>,
    actor: &str,
) -> Result<()> {
    decide(ctx, uid, repo, mirror_id, entry, actor, PendingStatus::Approved).await
}

/// Cancels one queued deletion, pending or approved, as `actor`: nothing is
/// deleted for it until the ref is re-planned at another sha. Cancelling a
/// cancelled entry again is a no-op. Audited as [`AUDIT_DELETION_CANCELLED`].
///
/// # Errors
///
/// [`DecisionRefused`] when there is no such entry or it was re-planned at
/// another sha; a bucket error.
pub async fn cancel(
    ctx: &AppContext,
    uid: &Uid,
    repo: &str,
    mirror_id: &str,
    entry: PendingRef<'_>,
    actor: &str,
) -> Result<()> {
    decide(ctx, uid, repo, mirror_id, entry, actor, PendingStatus::Cancelled).await
}

async fn decide(
    ctx: &AppContext,
    uid: &Uid,
    repo: &str,
    mirror_id: &str,
    entry: PendingRef<'_>,
    actor: &str,
    to: PendingStatus,
) -> Result<()> {
    let backend = ctx.backend();
    let collection = pending_collection(uid, mirror_id);
    let name = entry_name(entry.side, entry.ref_name);
    for attempt in 1..=DECIDE_MAX_RETRIES {
        let (stored, etag) = collection
            .get::<PendingDeletion>(backend.as_ref(), &ctx.cipher, &name)
            .await?;
        let Some(mut stored) = stored else {
            return Err(DecisionRefused::NotFound.into());
        };
        if stored.expected_sha != entry.expected_sha {
            return Err(DecisionRefused::ShaChanged.into());
        }
        if stored.status == to {
            return Ok(());
        }
        if stored.status == PendingStatus::Cancelled {
            return Err(DecisionRefused::Cancelled.into());
        }
        stored.status = to;
        stored.decided_by = Some(actor.to_string());
        stored.decided_at = Some(now());
        match collection
            .put(backend.as_ref(), &ctx.cipher, &name, &stored, etag.as_deref())
            .await?
        {
            Cas::Ok => {
                let action = match to {
                    PendingStatus::Approved => AUDIT_DELETION_APPROVED,
                    PendingStatus::Cancelled => AUDIT_DELETION_CANCELLED,
                    PendingStatus::Pending => AUDIT_DELETION_PENDING,
                };
                gitquarry_core::storage::audit::record(
                    backend.as_ref(),
                    &ctx.cipher,
                    actor,
                    action,
                    repo,
                    Some(format!(
                        "mirror {mirror_id}: {} {} at {}",
                        entry.side.as_str(),
                        entry.ref_name,
                        entry.expected_sha
                    )),
                )
                .await;
                return Ok(());
            }
            Cas::Conflict if attempt < DECIDE_MAX_RETRIES => {
                gitquarry_core::storage::cas_retry_backoff(attempt).await;
            }
            Cas::Conflict => break,
        }
    }
    bail!(
        "too many CAS conflicts deciding the pending deletion of '{}' on mirror '{mirror_id}' (giving up after {DECIDE_MAX_RETRIES} attempts)",
        entry.ref_name
    )
}
