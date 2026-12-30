//! Applying the deletions one mirror run planned (#258,
//! `docs/external-mirror-concept.md` §5, §7 and §8.1).
//!
//! Only a run that may delete calls in here (`engine::SyncTrigger`), and only
//! for a mirror whose `deletions` mode isn't `Off`. Every deletion is applied
//! against the sha the plan saw, never whatever the ref holds by then: a lease
//! on the forge, a manifest compare-and-swap here.

use super::pending::{
    AUDIT_DELETION_APPLIED, AUDIT_DELETION_BLOCKED, AUDIT_DELETION_PENDING, PendingKind, PendingStatus,
    discard_applied, list_named, record_applied, record_pending, remove_queued,
};
use super::plan::{DeletionBlock, DeletionCandidate, DeletionDecision, DeletionSide, ProtectedRefs, plan_deletions};
use crate::access::{ExternalMirror, RefStatusReason};
use crate::archived::{MirrorWrites, WritesRefused};
use crate::notice::{HeldRef, SyncNotice};
use crate::ref_state::RefChanges;
use anyhow::{Context, Result};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::mirror::policy::refuses_deletion;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::remote::Remote;
use gitquarry_wire::without_contents;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;
use std::path::Path;
use tracing::warn;

/// What the deletion phase of one run did, for the ref loop that follows it
/// and for the run's report.
#[derive(Debug, Default)]
pub(crate) struct DeletionRun {
    /// The reason each ref still deleted on one side carries in its
    /// `ref_status` entry, which the ref loop writes.
    pub(crate) reasons: BTreeMap<String, RefStatusReason>,
    /// Deleted on the other side too and forgotten: the ref loop must not
    /// record them again from its stale view of both sides.
    pub(crate) applied: Vec<String>,
    /// Waiting in the `Confirm` queue for a user.
    pub(crate) pending: Vec<String>,
    /// Why a circuit breaker applied nothing, with every candidate named.
    pub(crate) blocked: Option<String>,
    /// [`Self::blocked`] for a reader's language.
    pub(crate) notice: Option<SyncNotice>,
    /// `(ref, error)` for a deletion that was refused or failed; already
    /// redacted. The ref loop records them as errors and leaves them.
    pub(crate) failed: Vec<(String, String)>,
    /// The repo was archived or deleted, or the mirror changed, while the phase
    /// ran: the deletions left wait, approvals included.
    pub(crate) refused: Option<WritesRefused>,
}

/// Why one deletion wasn't applied.
enum Failure {
    /// The surviving side moved since the plan read it: the lease or the
    /// manifest's compare-and-swap refused. Nothing changed; the next run
    /// plans it again and sees the conflict.
    Conflict(String),
    /// Refused by a rule or failed on its own; the other deletions go on.
    Failed(String),
    /// The forge couldn't be reached at all. Further pushes to it this run
    /// would only fail the same way, so no other remote deletion is tried.
    Transport(String),
    /// The bucket failed, or the forge went away, and the deletion may have
    /// landed or still land. Its record stays; a forge gets no further push
    /// this run, as in [`Self::Transport`].
    Unknown(String),
    /// The repo is archived or deleted by now, or the mirror changed. Nothing was
    /// written, and nothing else is deleted this run on either side.
    Refused(WritesRefused),
}

impl Failure {
    /// The same error, for a deletion that may have landed all the same.
    fn into_unknown(self) -> Self {
        match self {
            Self::Conflict(error) | Self::Failed(error) | Self::Transport(error) | Self::Unknown(error) => {
                Self::Unknown(error)
            }
            Self::Refused(refused) => Self::Refused(refused),
        }
    }
}

/// The run-wide inputs every deletion needs.
struct Applier<'a> {
    ctx: &'a AppContext,
    resolved: &'a ResolvedRepo,
    mirror: &'a ExternalMirror,
    bare_repo: &'a Path,
    /// The repo's name, the target its audit entries are recorded under.
    repo: &'a str,
}

/// Plans this run's deletions from both sides' refs and applies what the plan
/// and the mirror's mode allow: every candidate under `Auto`, the approved
/// entries still at the planned sha under `Confirm`. A blocked plan applies
/// nothing and says why; a `Confirm` plan queues what is new.
///
/// Sequential and per-ref: one deletion failing never stops the others,
/// except that a forge that can't be reached gets no further push this run.
///
/// # Errors
///
/// The repo's config, manifest or the mirror's queue can't be read or
/// written; nothing is deleted then.
pub(crate) async fn run_deletions(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    bare_repo: &Path,
    local: &HashMap<String, String>,
    remote: &HashMap<String, String>,
) -> Result<DeletionRun> {
    let config = resolved.remote.get_repo_config_uncached().await?;
    let (manifest, _etag) = resolved.remote.get_latest_manifest().await?;
    let released_tags = released_tags(&resolved.remote).await?;
    let plan = plan_deletions(
        mirror,
        local,
        remote,
        &ProtectedRefs::new(&config, manifest.head.as_deref(), &released_tags),
    );
    let actor = mirror_actor(mirror);
    // `full_name` is what the settings tab audits a repo under; a repo
    // record without one still gets an entry that names it.
    let repo = match config.full_name.as_str() {
        "" => resolved.uid.as_str(),
        name => name,
    };
    let mut run = DeletionRun {
        reasons: plan.reasons(),
        ..Default::default()
    };
    if let DeletionDecision::Blocked(block) = plan.decision {
        let message = blocked_message(block, &plan.candidates, mirror.last_synced.len());
        // A breaker that stays tripped plans the same message every sweep,
        // and the previous one is the mirror's `last_error`: audited when it
        // first trips (or its candidates change), not once per sweep. A run
        // whose per-ref error took `last_error`'s place audits it again.
        if mirror.last_error.as_deref() != Some(message.as_str()) {
            audit(
                ctx,
                &actor,
                AUDIT_DELETION_BLOCKED,
                repo,
                format!("{}: {message}", mirror.id),
            )
            .await;
        }
        run.blocked = Some(message);
        let refs = plan
            .candidates
            .iter()
            .map(|c| HeldRef {
                side: c.side,
                ref_name: c.ref_name.clone(),
            })
            .collect();
        run.notice = Some(match block {
            DeletionBlock::RemoteEmpty => SyncNotice::DeletionsRemoteEmpty { refs },
            DeletionBlock::Capped { cap } => SyncNotice::DeletionsCapped { cap, refs },
        });
        return Ok(run);
    }

    let update = record_pending(ctx, &resolved.uid, mirror, &plan).await?;
    for queued in &update.queued {
        audit(ctx, &actor, AUDIT_DELETION_PENDING, repo, detail(mirror, queued)).await;
    }
    let queue = match plan.candidates.is_empty() {
        true => Vec::new(),
        // Past the cache, or a deletion the user has just cancelled from
        // another process would still read as approved.
        false => list_named(ctx.latest_backend().as_ref(), &ctx.cipher, &resolved.uid, &mirror.id).await?,
    };
    let mut approved = Vec::with_capacity(plan.candidates.len());
    for candidate in &plan.candidates {
        let entry = queue.iter().map(|(_name, entry)| entry).find(|e| {
            e.kind == PendingKind::Ref
                && !e.status.is_record()
                && e.remote_generation == mirror.remote_generation
                && e.side == candidate.side
                && e.ref_name == candidate.ref_name
        });
        match (plan.decision, entry) {
            // A user's "don't" outlives a later switch to `Auto`; only a new
            // sha, which `record_pending` queues afresh, undoes it.
            (_, Some(e)) if e.status == PendingStatus::Cancelled => {
                run.reasons
                    .insert(candidate.ref_name.clone(), RefStatusReason::DeletedOneSide);
            }
            (DeletionDecision::Apply, _) => approved.push((candidate, actor.clone(), None)),
            // `record_pending` above re-queued an entry planned at another
            // sha as pending; the sha is checked again because the queue was
            // read since.
            (DeletionDecision::Queue, Some(e))
                if e.status == PendingStatus::Approved && e.expected_sha == candidate.expected_sha =>
            {
                approved.push((
                    candidate,
                    e.decided_by.clone().unwrap_or_else(|| actor.clone()),
                    e.decided_at.clone(),
                ));
            }
            (DeletionDecision::Queue, _) => run.pending.push(candidate.ref_name.clone()),
            (DeletionDecision::Nothing | DeletionDecision::Blocked(_), _) => {}
        }
    }

    let applier = Applier {
        ctx,
        resolved,
        mirror,
        bare_repo,
        repo,
    };
    let mut forge_unreachable = false;
    for (candidate, decided_by, decided_at) in approved {
        if candidate.side == DeletionSide::Remote && forge_unreachable {
            continue;
        }
        let ref_name = &candidate.ref_name;
        match applier.apply(candidate, &decided_by, decided_at.as_deref()).await {
            Ok(()) => {
                run.reasons.remove(ref_name);
                run.applied.push(ref_name.clone());
            }
            Err(Failure::Conflict(error)) => {
                warn!(repo = %resolved.uid, mirror = %mirror.id, ref_name, %error, "deletion lost its lease, not applied");
                run.reasons.insert(ref_name.clone(), RefStatusReason::DeleteConflict);
            }
            Err(Failure::Refused(refused)) => {
                run.refused = Some(refused);
                break;
            }
            Err(Failure::Failed(error)) => run.failed.push((ref_name.clone(), error)),
            Err(Failure::Unknown(error)) => {
                forge_unreachable |= candidate.side == DeletionSide::Remote;
                run.failed.push((ref_name.clone(), error));
            }
            Err(Failure::Transport(error)) => {
                forge_unreachable = true;
                run.failed.push((ref_name.clone(), error));
            }
        }
    }
    Ok(run)
}

impl Applier<'_> {
    /// Another look at the mirror's settings: the plan is as old as its slowest
    /// deletion.
    async fn same_mirror(&self) -> Result<(), Failure> {
        let writes = MirrorWrites {
            ctx: self.ctx,
            resolved: self.resolved,
            mirror: self.mirror,
        };
        writes.same_mirror().await.map_err(|refused| match refused {
            WritesRefused::Unread(_) => Failure::Failed(refused.to_string()),
            refused => Failure::Refused(refused),
        })
    }

    /// Records the deletion, applies it, and only then forgets the ref and
    /// audits it. The record comes first so a deletion that lands is never
    /// without what restores it; one that can't land takes its record back.
    async fn apply(
        &self,
        candidate: &DeletionCandidate,
        decided_by: &str,
        decided_at: Option<&str>,
    ) -> Result<(), Failure> {
        let (ctx, uid, mirror) = (self.ctx, &self.resolved.uid, self.mirror);
        let record = record_applied(ctx, uid, mirror, candidate, decided_by, decided_at)
            .await
            .map_err(|e| {
                Failure::Failed(format!(
                    "couldn't record the deletion, so it wasn't applied: {}",
                    without_contents(&e)
                ))
            })?;
        let deleted = match candidate.side {
            DeletionSide::Remote => self.delete_remote(candidate).await,
            DeletionSide::Local => self.delete_local(candidate).await,
        };
        if let Err(failure) = deleted {
            if matches!(failure, Failure::Unknown(_)) {
                return Err(failure);
            }
            if let Err(e) = discard_applied(ctx, uid, &mirror.id, &record).await {
                warn!(repo = %uid, mirror = %mirror.id, record, error = %without_contents(&e), "couldn't discard the record of a deletion that wasn't applied");
            }
            return Err(failure);
        }
        let ref_name = &candidate.ref_name;
        // Logged, not returned: the deletion did land. A `last_synced` entry
        // left behind is dropped by the next run, which sees the ref gone
        // from both sides; a queue entry left behind is dropped by the next
        // `record_pending`, since the ref is no longer a candidate.
        let mut gone = RefChanges::default();
        gone.forget(ref_name);
        if let Err(e) = gone.write(ctx, uid, mirror).await {
            warn!(repo = %uid, mirror = %mirror.id, ref_name, error = %without_contents(&e), "deleted, but couldn't forget the ref");
        }
        if let Err(e) = remove_queued(ctx, uid, &mirror.id, candidate.side, ref_name).await {
            warn!(repo = %uid, mirror = %mirror.id, ref_name, error = %without_contents(&e), "deleted, but couldn't clear its queue entry");
        }
        audit(
            ctx,
            decided_by,
            AUDIT_DELETION_APPLIED,
            self.repo,
            detail(mirror, candidate),
        )
        .await;
        Ok(())
    }

    /// `git push --atomic --force-with-lease=<ref>:<expected> <url> :<ref>`:
    /// the forge deletes the ref only if it still holds the planned sha.
    ///
    /// The push can fail after the forge deleted the ref, when only its answer
    /// is lost, so the forge is asked again before the deletion counts as not
    /// made: without its record a repack drops the commits.
    async fn delete_remote(&self, candidate: &DeletionCandidate) -> Result<(), Failure> {
        let mirror = self.mirror;
        if !mirror.direction.allows_push() {
            return Err(Failure::Failed(
                "a mirror that can't push tried to delete on the forge".to_string(),
            ));
        }
        let ref_name = &candidate.ref_name;
        // The plan was made before the deletions ahead of this one, and from a
        // served mirror that another process's push may not have reached.
        let remote = &self.resolved.remote;
        let config = remote.get_repo_config_uncached().await.map_err(bucket_failure)?;
        if let Some(refused) = WritesRefused::by(&config) {
            return Err(Failure::Refused(refused));
        }
        let (manifest, _etag) = remote.get_latest_manifest().await.map_err(bucket_failure)?;
        if manifest.refs.contains_key(ref_name) {
            return Err(Failure::Conflict(format!(
                "'{ref_name}' is in this repo again; not deleted on the forge"
            )));
        }
        if ProtectedRefs::new(&config, manifest.head.as_deref(), &BTreeSet::new()).covers(ref_name) {
            return Err(Failure::Failed(format!(
                "'{ref_name}' became protected or this repo's default branch; not deleted on the forge"
            )));
        }
        self.same_mirror().await?;
        let token = mirror.token.expose();
        let pushed = crate::git_remote::push_atomic_with_leases(
            self.bare_repo,
            &mirror.remote_url,
            token,
            &[(ref_name.clone(), candidate.expected_sha.clone())],
            &[format!(":{ref_name}")],
            self.ctx.mirror_pack_memory,
        )
        .await;
        let Err(e) = pushed else {
            return Ok(());
        };
        let error = without_contents(&e);
        let failure = classify_push_error(&error, crate::git_remote::redact_secrets(&error, &[token]));
        let now = match crate::git_remote::ls_remote_refs(&mirror.remote_url, token).await {
            Ok(mut refs) => refs.remove(ref_name),
            Err(unread) => {
                let unread = crate::git_remote::redact_secrets(&without_contents(&unread), &[token]);
                warn!(repo = %self.resolved.uid, mirror = %mirror.id, ref_name, error = %unread, "couldn't tell whether a deletion landed on the forge, its record is kept");
                return Err(failure.into_unknown());
            }
        };
        match now {
            None => Ok(()),
            // Without an answer to the push, another sha may be a ref pushed
            // again after this deletion landed.
            Some(sha) if sha != candidate.expected_sha && matches!(failure, Failure::Transport(_)) => {
                Err(failure.into_unknown())
            }
            Some(_not_deleted) => Err(failure),
        }
    }

    /// Removes the ref from the manifest by compare-and-swap, only while it
    /// still holds the planned sha (the counterpart of the lease in
    /// `pulled_refs::persist_pulled_refs`), then from the bare repo.
    ///
    /// Its objects stay in the repo's packs in the bucket, which nothing here
    /// rewrites; that is what a restore recreates the ref from (§8.1).
    async fn delete_local(&self, candidate: &DeletionCandidate) -> Result<(), Failure> {
        let ref_name = &candidate.ref_name;
        if !self.mirror.direction.allows_pull() {
            return Err(Failure::Failed(
                "a mirror that can't pull tried to delete here".to_string(),
            ));
        }
        let remote = &self.resolved.remote;
        let config = remote.get_repo_config_uncached().await.map_err(bucket_failure)?;
        if let Some(refused) = WritesRefused::by(&config) {
            return Err(Failure::Refused(refused));
        }
        self.same_mirror().await?;
        // Decision #278 (#275): a tag can't go while its release exists, or
        // the release is left without a tag and a later tag of that name
        // inherits it. The plan already kept out every tag released when it
        // was made; this catches a release created since.
        if let Some(tag) = ref_name.strip_prefix("refs/tags/")
            && remote.release_is_stored(tag).await.map_err(bucket_failure)?
        {
            return Err(Failure::Failed(format!(
                "tag '{tag}' has a release here; delete the release first"
            )));
        }
        let max = crate::pulled_refs::MANIFEST_CAS_MAX_RETRIES;
        for attempt in 1..=max {
            let (mut manifest, etag) = remote.get_latest_manifest().await.map_err(bucket_failure)?;
            if let Some(reason) = refuses_deletion(&config, manifest.head.as_deref(), ref_name) {
                return Err(Failure::Failed(format!("refused by this repo's own policy: {reason}")));
            }
            if manifest.refs.get(ref_name) != Some(&candidate.expected_sha) {
                return Err(Failure::Conflict(format!(
                    "'{ref_name}' changed in this repo since the sync read it at {}; not deleted",
                    candidate.expected_sha
                )));
            }
            manifest.refs.remove(ref_name);
            let written = match remote.put_manifest(&manifest, etag.as_deref()).await {
                Ok(written) => written,
                Err(e) => match remote.settle_manifest().await {
                    Ok(now) if !now.refs.contains_key(ref_name) => Cas::Ok,
                    Ok(_still_there) => return Err(bucket_failure(e)),
                    Err(unsettled) => {
                        warn!(repo = %self.resolved.uid, ref_name, error = %without_contents(&unsettled), "couldn't tell whether a deletion landed, its record is kept");
                        return Err(Failure::Unknown(without_contents(&e)));
                    }
                },
            };
            match written {
                Cas::Ok => {
                    // Best-effort: the manifest is what every reader goes
                    // by, and the next `open_mirror` drops from the bare
                    // repo any ref the manifest no longer has.
                    if let Err(e) = gitquarry_core::git::delete_ref(self.bare_repo, ref_name).await {
                        warn!(repo = %self.resolved.uid, ref_name, error = %without_contents(&e), "deleted from the manifest, not yet from the bare repo");
                    }
                    return Ok(());
                }
                Cas::Conflict if attempt < max => gitquarry_core::storage::cas_retry_backoff(attempt).await,
                Cas::Conflict => break,
            }
        }
        Err(Failure::Failed(format!(
            "too many CAS conflicts deleting '{ref_name}' from the manifest (giving up after {max} attempts)"
        )))
    }
}

/// The tags with a release in this repo, for [`ProtectedRefs::released_tags`].
///
/// # Errors
///
/// The releases can't be listed; the caller then plans and deletes nothing,
/// rather than risk deleting a tag whose release it couldn't see.
pub(super) async fn released_tags(repo: &Remote) -> Result<BTreeSet<String>> {
    Ok(repo
        .list_release_tags()
        .await
        .context("listing this repo's releases before planning deletions")?
        .into_iter()
        .collect())
}

fn bucket_failure(e: anyhow::Error) -> Failure {
    Failure::Failed(without_contents(&e))
}

/// Tells a lost lease from a refusal from a forge that can't be reached, by
/// git's own report of the push. git says `stale info` when the lease fails
/// against what the forge advertised; when the ref moves after that, during
/// the push, the forge's own ref transaction fails instead
/// ([git-push: --force-with-lease](https://git-scm.com/docs/git-push#Documentation/git-push.txt---force-with-leaseltrefnamegtltexpectgt)).
/// Any other `rejected` is the forge refusing this one ref (a hook, a
/// protection rule there). No such line at all means git never got as far as
/// a per-ref answer.
///
/// Read off the raw `error`, since redacting a token can cut through these
/// words; `redacted` is what is kept.
fn classify_push_error(error: &str, redacted: String) -> Failure {
    const LOST_LEASE: [&str; 4] = [
        "stale info",
        "failed to update ref",
        "cannot lock ref",
        "atomic transaction failed",
    ];
    if LOST_LEASE.iter().any(|needle| error.contains(needle)) {
        Failure::Conflict(redacted)
    } else if error.contains("rejected") {
        Failure::Failed(redacted)
    } else {
        Failure::Transport(redacted)
    }
}

fn mirror_actor(mirror: &ExternalMirror) -> String {
    format!("mirror:{}", mirror.id)
}

fn detail(mirror: &ExternalMirror, candidate: &DeletionCandidate) -> String {
    format!(
        "{}: {} {} at {}",
        mirror.id,
        candidate.side.as_str(),
        candidate.ref_name,
        candidate.expected_sha
    )
}

async fn audit(ctx: &AppContext, actor: &str, action: &str, repo: &str, detail: String) {
    gitquarry_core::storage::audit::record(ctx.backend().as_ref(), &ctx.cipher, actor, action, repo, Some(detail))
        .await;
}

/// The mirror's `last_error` for a run a breaker stopped: what tripped, what
/// to do about it, and every deletion it held back.
fn blocked_message(block: DeletionBlock, candidates: &[DeletionCandidate], synced: usize) -> String {
    let mut list = String::new();
    for (i, c) in candidates.iter().enumerate() {
        let separator = if i == 0 { "" } else { ", " };
        let _ = write!(list, "{separator}{} {}", c.side.as_str(), c.ref_name);
    }
    match block {
        DeletionBlock::RemoteEmpty => format!(
            "deletions blocked: the forge lists no branch or tag while {synced} ref(s) were synced, which a wrong \
             URL, an empty repository or a token that sees nothing look like too; nothing was deleted. Held back: \
             {list}"
        ),
        DeletionBlock::Capped { cap } => format!(
            "deletions blocked: {} ref(s) to delete is over this mirror's cap of {cap} per run; nothing was \
             deleted. Raise max_deletions_per_run or delete them by hand. Held back: {list}",
            candidates.len()
        ),
    }
}
