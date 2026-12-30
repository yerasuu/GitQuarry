//! The `Confirm` queue: deletions a mirror run found and a user has to
//! approve before a later run applies them (§7.3 of
//! `docs/external-mirror-concept.md`).
//!
//! One object per `(side, ref)` under
//! `repos/<uid>/mirrors/<id>/pending-deletions`, hand-built for the same
//! reason as `access::mr_links_collection`: the path needs the repo's `Uid`
//! and the mirror's id at runtime. The release phase queues its deletions in
//! the same collection, as [`PendingKind::Release`] entries under names of
//! their own (`super::release_queue`).

use super::plan::{DeletionCandidate, DeletionClass, DeletionDecision, DeletionPlan, DeletionSide};
use crate::access::{self, ExternalMirror};
use anyhow::{Result, bail};
use gitquarry_core::app::AppContext;
use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, REPOS_PREFIX};
use gitquarry_wire::time::unix_secs;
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
/// Audit action for a deletion a run applied, with actor `mirror:<id>` for
/// `Auto` or the user who approved it for `Confirm`.
pub const AUDIT_DELETION_APPLIED: &str = "mirror.deletion.applied";
/// Audit action for a run whose deletions a circuit breaker blocked, with
/// actor `mirror:<id>`.
pub const AUDIT_DELETION_BLOCKED: &str = "mirror.deletion.blocked";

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
    /// The record of a deletion a run applied, written before the ref was
    /// deleted and kept for the mirror's
    /// [`ExternalMirror::applied_retention`] so the ref can be recreated at
    /// `expected_sha`. Each one is its own entry, apart from the
    /// queue's one entry per side and ref, so a ref deleted twice keeps both
    /// records and [`record_pending`] never touches it. In such an entry
    /// `created_at` is when the deletion was applied, `decided_by` is
    /// `mirror:<id>` for `Auto` or the user who approved it for `Confirm`, and
    /// `decided_at` when that was decided.
    ///
    /// Also what keeps commits a sync pulled and never stored
    /// (`deletion::unsaved`). Its `decided_at` stays `None` until their
    /// objects are in the bucket ([`PendingDeletion::is_kept`]).
    Applied,
    /// An [`Self::Applied`] record whose ref a user restored
    /// (`deletion::restore_deleted_ref`), with `restored_by` and
    /// `restored_at`. Kept as history until the same retention ends, but no
    /// longer restorable, and its objects are no longer kept by
    /// `gitquarry repack`: the restored ref reaches them now.
    Restored,
}

impl PendingStatus {
    /// The history of a deletion that happened, not part of the queue.
    pub fn is_record(self) -> bool {
        matches!(self, PendingStatus::Applied | PendingStatus::Restored)
    }
}

/// What a queued deletion removes.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PendingKind {
    /// A branch or tag. The default because every entry written before
    /// release deletions were queued is one, and carries no kind.
    #[default]
    Ref,
    /// A release, or one of its assets when [`PendingDeletion::asset`] is
    /// set. Never an [`PendingStatus::Applied`] record: a local one goes to
    /// the release trash, which is what restores it.
    Release,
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
    /// Who restored the deleted ref; only on a [`PendingStatus::Restored`]
    /// record.
    #[serde(default)]
    pub restored_by: Option<String>,
    #[serde(default)]
    pub restored_at: Option<String>,
    #[serde(default)]
    pub kind: PendingKind,
    /// The release's tag; only on a [`PendingKind::Release`] entry, whose
    /// `ref_name` and `expected_sha` stay empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tag: String,
    /// The asset's file name, when the entry deletes one asset rather than
    /// the release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset: Option<String>,
    /// What a [`PendingKind::Release`] deletion is applied against, as the
    /// run judged it: the local release's etag, the local asset's sha256, or
    /// the forge's id of the release or asset. An approval only counts for
    /// this value; a release that moved on is queued afresh.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub precondition: String,
    /// The [`ExternalMirror::remote_generation`] this was judged on or applied
    /// under. A queue entry of another one is as good as gone: its decision was
    /// about a remote the mirror no longer stands for.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub remote_generation: String,
}

impl PendingDeletion {
    /// Whether the bucket holds the objects of this applied record. `false`
    /// only for one whose objects a run was still uploading, which nothing may
    /// be restored from: the ref would name what the bucket doesn't have.
    pub(super) fn is_kept(&self) -> bool {
        self.decided_at.is_some()
    }

    fn queued(candidate: &DeletionCandidate, mirror: &ExternalMirror) -> Self {
        PendingDeletion {
            ref_name: candidate.ref_name.clone(),
            side: candidate.side,
            expected_sha: candidate.expected_sha.clone(),
            class: candidate.class,
            created_at: now(),
            status: PendingStatus::Pending,
            decided_by: None,
            decided_at: None,
            restored_by: None,
            restored_at: None,
            kind: PendingKind::Ref,
            tag: String::new(),
            asset: None,
            precondition: String::new(),
            remote_generation: mirror.remote_generation.clone(),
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
    /// Approving in an archived repo, where no mirror deletes anything on
    /// either side.
    Archived,
    /// The release or asset was queued again against another etag, sha256
    /// or forge id since the user saw it.
    ReleaseChanged,
}

impl std::fmt::Display for DecisionRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DecisionRefused::NotFound => "no such pending deletion",
            DecisionRefused::ShaChanged => "the ref changed since this deletion was planned; review it again",
            DecisionRefused::Cancelled => "this deletion was cancelled",
            DecisionRefused::Archived => "the repo is archived and read-only: unarchive it first",
            DecisionRefused::ReleaseChanged => "the release changed since this deletion was planned; review it again",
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

pub(super) fn pending_collection(uid: &Uid, mirror_id: &str) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/mirrors/{mirror_id}/pending-deletions")).without_history()
}

/// The ref name is hex-encoded: it carries `/` and characters an object key
/// segment can't, and hex keeps one entry per ref without any escaping
/// rules to get wrong (decision #278, point 6, does the same for release
/// links).
fn entry_name(side: DeletionSide, ref_name: &str) -> String {
    let mut name = String::with_capacity(side.as_str().len() + 1 + ref_name.len() * 2);
    name.push_str(side.as_str());
    name.push('-');
    push_hex(&mut name, ref_name);
    name
}

pub(super) fn push_hex(name: &mut String, text: &str) {
    for byte in text.bytes() {
        let _ = write!(name, "{byte:02x}");
    }
}

pub(super) fn now() -> String {
    gitquarry_core::storage::audit::format_unix_secs(unix_secs())
}

/// Prefix of every applied-deletion record's name. Ref entries start with
/// a side (`local-`, `remote-`) and release entries with `release-` or
/// `asset-`, so none shares a name.
const APPLIED_PREFIX: &str = "applied-";

/// Every queued deletion of one mirror, whatever its status, in ref order.
pub async fn list_pending(ctx: &AppContext, uid: &Uid, mirror_id: &str) -> Result<Vec<PendingDeletion>> {
    Ok(list_named(ctx.backend().as_ref(), &ctx.cipher, uid, mirror_id)
        .await?
        .into_iter()
        .map(|(_name, entry)| entry)
        .collect())
}

/// [`list_pending`] with each entry's object name; two records of one ref
/// in the order they were written.
pub(crate) async fn list_named(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    mirror_id: &str,
) -> Result<Vec<(String, PendingDeletion)>> {
    let collection = pending_collection(uid, mirror_id);
    let names = collection.list_names(backend).await?;
    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        if let (Some(entry), _) = collection.get::<PendingDeletion>(backend, cipher, &name).await? {
            entries.push((name, entry));
        }
    }
    entries.sort_by(|(_, a), (_, b)| {
        (a.kind == PendingKind::Release)
            .cmp(&(b.kind == PendingKind::Release))
            .then(a.ref_name.cmp(&b.ref_name))
            .then(a.tag.cmp(&b.tag))
            .then(a.asset.cmp(&b.asset))
            .then(a.side.as_str().cmp(b.side.as_str()))
            .then(a.created_at.cmp(&b.created_at))
    });
    Ok(entries)
}

/// The record of a deletion a mirror applied, still within that mirror's
/// [`ExternalMirror::applied_retention`]: a ref that can be restored, and
/// so objects `gitquarry repack` must keep.
#[derive(Debug, Clone)]
pub struct RestorePoint {
    pub mirror_id: String,
    pub record: PendingDeletion,
}

/// Every [`RestorePoint`] of every mirror of the repo.
///
/// Only mirrors that exist count: deleting one (`domain::delete`) purges its
/// records, so a record never outlives its mirror to protect objects.
///
/// # Errors
///
/// A mirror or one of its records can't be read. `gitquarry repack` then
/// fails rather than drop objects a record it couldn't read still needs.
pub async fn restore_points(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<Vec<RestorePoint>> {
    let mut points = Vec::new();
    for mirror in access::list_external_mirrors(backend, cipher, uid).await? {
        let cutoff = retention_cutoff(&mirror);
        for (_name, record) in list_named(backend, cipher, uid, &mirror.id).await? {
            if record.kind == PendingKind::Ref && record.status == PendingStatus::Applied && !expired(&record, &cutoff)
            {
                points.push(RestorePoint {
                    mirror_id: mirror.id.clone(),
                    record,
                });
            }
        }
    }
    Ok(points)
}

/// Brings the ref entries of the queue in line with `plan`, so that they
/// are exactly the plan's candidates, beside the records of applied
/// deletions and the release entries, which the release phase keeps. Idempotent: the same plan twice writes nothing the
/// second time.
///
/// - A candidate already queued at the same sha keeps its entry and status,
///   so an approval or a cancellation survives re-planning.
/// - A candidate queued at another sha, or for another remote
///   ([`PendingDeletion::remote_generation`]), gets a fresh pending entry:
///   whatever was decided was decided about something else.
/// - An entry that isn't a candidate any more (the ref came back, or moved,
///   or deletions were turned off) is removed.
/// - New candidates are queued only when the plan's decision is
///   [`DeletionDecision::Queue`]; an `Auto` plan applies them instead.
/// - An [`PendingStatus::Applied`] or [`PendingStatus::Restored`] record is
///   never touched: it is the history of a deletion, not part of the queue.
/// - A [`DeletionDecision::Blocked`] plan changes nothing: a breaker that
///   tripped says the run can't be trusted to tell what was deleted, so
///   neither can it tell what wasn't.
///
/// A concurrent write to one entry (a user deciding it meanwhile) leaves that
/// entry to the next run.
pub async fn record_pending(
    ctx: &AppContext,
    uid: &Uid,
    mirror: &ExternalMirror,
    plan: &DeletionPlan,
) -> Result<QueueUpdate> {
    let mut update = QueueUpdate::default();
    if matches!(plan.decision, DeletionDecision::Blocked(_)) {
        return Ok(update);
    }
    let queue_new = plan.decision == DeletionDecision::Queue;
    let backend = ctx.latest_backend();
    let collection = pending_collection(uid, &mirror.id);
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
        if entry.status.is_record() || entry.kind != PendingKind::Ref {
            continue;
        }
        match wanted.get(&name) {
            Some(candidate)
                if candidate.expected_sha == entry.expected_sha
                    && entry.remote_generation == mirror.remote_generation =>
            {
                present.insert(name);
            }
            Some(candidate) if queue_new => {
                present.insert(name.clone());
                let fresh = PendingDeletion::queued(candidate, mirror);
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
            let entry = PendingDeletion::queued(candidate, mirror);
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
/// name, the target the settings tab audits under). An approval from before the
/// repo was archived stands, and is applied once it is unarchived.
///
/// # Errors
///
/// [`DecisionRefused`] when the repo is archived, when there is no such entry,
/// when it was re-planned at another sha, or when it was cancelled; a bucket
/// error.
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
    let detail = format!(
        "mirror {mirror_id}: {} {} at {}",
        entry.side.as_str(),
        entry.ref_name,
        entry.expected_sha
    );
    let decision = Decision {
        name: entry_name(entry.side, entry.ref_name),
        kind: PendingKind::Ref,
        expected: entry.expected_sha,
        detail,
        actor,
        to,
    };
    decide_entry(ctx, uid, repo, mirror_id, decision).await
}

/// One user decision on one queue entry, whatever its kind.
pub(super) struct Decision<'a> {
    /// The entry's object name.
    pub(super) name: String,
    pub(super) kind: PendingKind,
    /// The `expected_sha` of a ref entry or the `precondition` of a release
    /// one, as the user saw it: the entry must still hold it.
    pub(super) expected: &'a str,
    /// The audit entry's detail.
    pub(super) detail: String,
    pub(super) actor: &'a str,
    pub(super) to: PendingStatus,
}

pub(super) async fn decide_entry(
    ctx: &AppContext,
    uid: &Uid,
    repo: &str,
    mirror_id: &str,
    decision: Decision<'_>,
) -> Result<()> {
    let Decision {
        name,
        kind,
        expected,
        detail,
        actor,
        to,
    } = decision;
    if to == PendingStatus::Approved && ctx.remote_for_uid(uid).get_repo_config_uncached().await?.archived {
        return Err(DecisionRefused::Archived.into());
    }
    let backend = ctx.backend();
    let collection = pending_collection(uid, mirror_id);
    for attempt in 1..=DECIDE_MAX_RETRIES {
        let (stored, etag) = collection
            .get::<PendingDeletion>(backend.as_ref(), &ctx.cipher, &name)
            .await?;
        let Some(mut stored) = stored.filter(|s| !s.status.is_record() && s.kind == kind) else {
            return Err(DecisionRefused::NotFound.into());
        };
        let (current, changed) = match kind {
            PendingKind::Ref => (&stored.expected_sha, DecisionRefused::ShaChanged),
            PendingKind::Release => (&stored.precondition, DecisionRefused::ReleaseChanged),
        };
        if current != expected {
            return Err(changed.into());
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
                    PendingStatus::Applied => AUDIT_DELETION_APPLIED,
                    PendingStatus::Restored => super::restore::AUDIT_DELETION_RESTORED,
                };
                gitquarry_core::storage::audit::record(
                    backend.as_ref(),
                    &ctx.cipher,
                    actor,
                    action,
                    repo,
                    Some(detail),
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
        "too many CAS conflicts deciding the pending deletion '{name}' on mirror '{mirror_id}' (giving up after {DECIDE_MAX_RETRIES} attempts)"
    )
}

/// Writes the record of `candidate` about to be deleted, before anything is
/// deleted, so that a deletion that lands is never without the record that
/// can undo it. Returns the record's name for [`discard_applied`].
///
/// `decided_by`/`decided_at` say who allowed the deletion and when: the
/// mirror itself in `Auto` (at this moment), the approving user in `Confirm`.
///
/// # Errors
///
/// A bucket error, or a record of the same name already there; either way
/// the caller must not delete the ref.
pub(crate) async fn record_applied(
    ctx: &AppContext,
    uid: &Uid,
    mirror: &ExternalMirror,
    candidate: &DeletionCandidate,
    decided_by: &str,
    decided_at: Option<&str>,
) -> Result<String> {
    let decided_at = decided_at.map_or_else(now, str::to_string);
    write_applied(ctx, uid, mirror, candidate, decided_by, Some(decided_at)).await
}

/// [`record_applied`] for commits whose objects the bucket doesn't have yet:
/// not restorable until the caller sets its `decided_at`, once it does.
pub(super) async fn record_unsaved(
    ctx: &AppContext,
    uid: &Uid,
    mirror: &ExternalMirror,
    candidate: &DeletionCandidate,
    decided_by: &str,
) -> Result<String> {
    write_applied(ctx, uid, mirror, candidate, decided_by, None).await
}

async fn write_applied(
    ctx: &AppContext,
    uid: &Uid,
    mirror: &ExternalMirror,
    candidate: &DeletionCandidate,
    decided_by: &str,
    decided_at: Option<String>,
) -> Result<String> {
    let secs = unix_secs();
    let created_at = gitquarry_core::storage::audit::format_unix_secs(secs);
    let name = format!(
        "{APPLIED_PREFIX}{}-{secs}",
        entry_name(candidate.side, &candidate.ref_name)
    );
    let record = PendingDeletion {
        ref_name: candidate.ref_name.clone(),
        side: candidate.side,
        expected_sha: candidate.expected_sha.clone(),
        class: candidate.class,
        decided_at,
        created_at,
        status: PendingStatus::Applied,
        decided_by: Some(decided_by.to_string()),
        restored_by: None,
        restored_at: None,
        kind: PendingKind::Ref,
        tag: String::new(),
        asset: None,
        precondition: String::new(),
        remote_generation: mirror.remote_generation.clone(),
    };
    match pending_collection(uid, &mirror.id)
        .put(ctx.backend().as_ref(), &ctx.cipher, &name, &record, None)
        .await?
    {
        Cas::Ok => Ok(name),
        Cas::Conflict => bail!("a deletion record named '{name}' already exists"),
    }
}

/// Removes the record [`record_applied`] wrote for a deletion that then
/// didn't happen (a lost lease, a refusal), so no record claims a deletion
/// that a restore would find undone.
pub(crate) async fn discard_applied(ctx: &AppContext, uid: &Uid, mirror_id: &str, name: &str) -> Result<()> {
    crate::discard::discard_record(ctx.backend().as_ref(), &pending_collection(uid, mirror_id), name).await
}

/// Removes the queue entry of a ref whose deletion was just applied: its
/// approval is spent, and the applied record now holds the history.
pub(crate) async fn remove_queued(
    ctx: &AppContext,
    uid: &Uid,
    mirror_id: &str,
    side: DeletionSide,
    ref_name: &str,
) -> Result<()> {
    let collection = pending_collection(uid, mirror_id);
    let name = entry_name(side, ref_name);
    collection.delete(ctx.backend().as_ref(), &ctx.cipher, &name).await?;
    Ok(())
}

/// Deletes every record of an applied deletion of `mirror`, restored or
/// not, older than its [`ExternalMirror::applied_retention`] and returns
/// how many.
///
/// Only the record expires on its own. The objects the ref pointed at stay
/// in the repo's packs in the bucket, which no sync ever rewrites; the one
/// thing that drops them is an operator's `gitquarry repack --apply`, which
/// keeps them only while the record is here (see
/// `docs/external-mirror-concept.md` §8.1).
pub(crate) async fn purge_expired_applied(ctx: &AppContext, uid: &Uid, mirror: &ExternalMirror) -> Result<usize> {
    let backend = ctx.backend();
    let collection = pending_collection(uid, &mirror.id);
    let cutoff = retention_cutoff(mirror);
    let mut purged = 0;
    for name in collection.list_names(backend.as_ref()).await? {
        if !name.starts_with(APPLIED_PREFIX) {
            continue;
        }
        let (Some(record), _etag) = collection
            .get::<PendingDeletion>(backend.as_ref(), &ctx.cipher, &name)
            .await?
        else {
            continue;
        };
        if record.status.is_record() && expired(&record, &cutoff) {
            collection.delete(backend.as_ref(), &ctx.cipher, &name).await?;
            purged += 1;
        }
    }
    Ok(purged)
}

/// The `created_at` before which a record of `mirror` has expired.
pub(super) fn retention_cutoff(mirror: &ExternalMirror) -> String {
    gitquarry_core::storage::audit::format_unix_secs(unix_secs().saturating_sub(mirror.applied_retention().as_secs()))
}

/// Whether `record` was created before `cutoff`. A record with no readable
/// `created_at` never expires: losing a restore point to a malformed date
/// is the worse mistake.
pub(super) fn expired(record: &PendingDeletion, cutoff: &str) -> bool {
    // Same fixed-width `YYYY-MM-DDTHH:MM:SSZ` on both sides, so the string
    // order is the time order.
    record.created_at.len() == cutoff.len() && record.created_at.as_str() < cutoff
}
