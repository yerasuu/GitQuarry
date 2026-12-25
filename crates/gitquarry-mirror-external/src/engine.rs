//! External mirror sync — push/pull against a non-gitquarry forge
//! (GitHub/GitLab/Codeberg), see `docs/external-mirror-concept.md`. Moved
//! out of `gitquarry-core::mirror::external` into its own crate
//! (`docs/external-mirror-concept.md`) purely for code
//! organization — `gitquarry-server` calls straight into this module
//! in-process (via `gitquarry_core::mirror::MirrorSyncHook`, since core
//! itself can't depend on this crate), the same process and bare-repo
//! filesystem `gitquarry_core::app::AppContext::open_mirror` already owns
//! the locking for.

use crate::access::{self, RefStatusReason, RefSyncStatus};
use crate::git_remote::peels_to_commit;
use crate::notice::SyncNotice;
use crate::pulled_refs::{Persisted, PulledRef, persist_pulled_refs};
use crate::rate_limit::limited_until;
use crate::ref_state::{CutSafe, RefChanges};
use crate::sweep_lease;
use crate::unsaved::take_back_unsaved_refs;
use anyhow::{Result, bail};
use futures::stream::{self, TryStreamExt};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::backup::replica_mark;
use gitquarry_core::storage::uid::Uid;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

/// How often [`run_periodic_sync`] sweeps every repo with at least one
/// enabled mirror — same granularity as `mirror::gc::SWEEP_INTERVAL`; no
/// reason for this to tick any faster than that, and no config knob for it
/// yet (Track A doesn't call for one — see `docs/external-mirror-concept.md`).
const SYNC_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Runs [`sync_all_repos_once`] on [`SYNC_INTERVAL`] until a drain starts —
/// `gitquarry-server` spawns this in-process at startup
/// (`Shutdown::spawn_periodic`), same as `mirror::gc::run_periodic_sweep`'s own tick.
/// Never exits on a tick failure, same discipline that sweep already
/// establishes.
pub async fn run_periodic_sync(ctx: Arc<AppContext>) {
    let mut ticker = tokio::time::interval(SYNC_INTERVAL);
    while ctx.shutdown.next_tick(&mut ticker).await {
        if let Err(e) = sync_all_repos_once(&ctx).await {
            warn!("sync tick failed: {e:#}");
        }
    }
}

/// Who asked for a sync, which decides what that run may do. The engine
/// never infers it: every entry point takes it from its caller, so a phase
/// that must not run under a latency bound checks
/// [`Self::may_change_history_or_delete`] instead of guessing.
#[derive(Debug, Clone, Copy)]
pub enum SyncTrigger {
    /// Before a clone, fetch or push is served
    /// (`gitquarry-server`'s `MirrorExternalHook`), bounded by that caller's
    /// timeout and cut off wherever it lands. Only fast-forward pushes and
    /// pulls of branches and tags, plus the bookkeeping that records them:
    /// never a deletion, a forced or non-fast-forward update, release work or
    /// any other step that a timeout mid-way could leave half done.
    PreServe,
    /// The periodic [`run_periodic_sync`] tick. Cut only by a drain or by
    /// [`REPO_SYNC_LIMIT`], as a process exit would cut it, so it may take
    /// every phase the mirror's own configuration enables.
    Sweep,
    /// A user's "sync now" click ([`sync_one_mirror_now`]). Same set as
    /// [`Self::Sweep`]; it differs only in surfacing the failure to the user.
    Manual,
}

impl SyncTrigger {
    /// `true` when this run may delete a ref, move one other than by
    /// fast-forward, or sync releases (#258, #266, #298). Those phases
    /// check this and skip themselves otherwise; the mirror's own settings
    /// still decide whether they run at all.
    pub fn may_change_history_or_delete(self) -> bool {
        match self {
            Self::PreServe => false,
            Self::Sweep | Self::Manual => true,
        }
    }
}

/// How many *different* repos sync at once. Bounded rather than sequential:
/// different repos share nothing — separate locks, separate mirrors,
/// usually separate forges — so one repo whose forge is slow (a git call
/// here can legitimately take minutes) must not push everybody else's
/// sweep behind it. Bounded rather than unbounded because the far side is
/// somebody's rate limit.
const REPO_SYNC_CONCURRENCY: usize = 4;

/// The most one repo's part of a sweep may take. The next tick waits for
/// every repo of this one, so a single call that never returns would end all
/// syncing until a restart. Above what one release asset of 2 GiB takes at
/// the slowest rate a transfer is allowed (a little over two hours).
const REPO_SYNC_LIMIT: Duration = Duration::from_secs(4 * 60 * 60);

/// One sweep: every repo indexed as having an enabled mirror (see
/// `gitquarry_core::storage::settings::list_repos_with_enabled_mirrors`'s
/// "hint, not a fact" doctrine). A repo failing (its mirrors collection
/// itself unreadable, say) only logs and doesn't affect the others —
/// [`sync_repo_mirrors`] already applies the same per-mirror tolerance one
/// level down, so this is the outermost layer of the same discipline, not a
/// new one.
///
/// Does nothing on a backup's replica, publishing included: its remotes are the
/// source's, which still syncs them, and here they would be compared with a
/// copy that is as old as the last backup.
async fn sync_all_repos_once(ctx: &AppContext) -> Result<()> {
    if replica_mark::is_replica(ctx.backend().as_ref()).await? {
        info!(
            mark = replica_mark::KEY,
            "mirror sweep skipped: this bucket is a backup's replica, so its mirrors only sync by hand"
        );
        return Ok(());
    }
    let uids = gitquarry_core::storage::settings::list_repos_with_enabled_mirrors(ctx.backend().as_ref()).await?;
    stream::iter(uids.into_iter().map(Ok::<_, anyhow::Error>))
        .try_for_each_concurrent(Some(REPO_SYNC_CONCURRENCY), |uid| async move {
            if ctx.shutdown.is_draining() {
                return Ok(());
            }
            if tokio::time::timeout(REPO_SYNC_LIMIT, sweep_repo(ctx, &uid))
                .await
                .is_err()
            {
                warn!(repo = %uid, limit_secs = REPO_SYNC_LIMIT.as_secs(), "mirror sweep took too long, cut");
            }
            Ok(())
        })
        .await
}

async fn sweep_repo(ctx: &AppContext, uid: &Uid) {
    let resolved = ResolvedRepo {
        remote: ctx.remote_for_uid(uid),
        uid: uid.clone(),
    };
    if let Err(e) = sync_repo_mirrors(ctx, &resolved, SyncTrigger::Sweep).await {
        warn!("sync failed for repo {uid}: {e:#}");
    }
    if ctx.shutdown.is_draining() {
        return;
    }
    // Here and not in `sync_repo_mirrors`, which the pre-serve hook
    // also calls: a publish changes nothing a clone is served, and a
    // run cut short by that hook's few-second timeout would leave no
    // record of what it did.
    if let Err(e) = crate::publish::run::publish_repo_mirrors(ctx, &resolved).await {
        warn!(repo = %uid, error = %format!("{e:#}"), "publish sweep failed");
    }
}

/// Lock key for a whole sweep of one repo — deliberately *not* the repo's
/// own key (`AppContext::open_mirror`'s), which [`sync_mirror_once`] takes
/// while it runs and which every clone and push needs too.
///
/// Two sweeps of the same repo used to be able to interleave: Track A
/// serialized itself on the repo lock, but [`crate::mr_sync`] runs after
/// that guard is dropped and took no lock at all, so two concurrent
/// triggers (two git requests through `mirror::sync_external_before_serving`,
/// or one of those racing the periodic tick) both discovered the same
/// unlinked MR and both created it — duplicate MRs upstream, duplicate
/// imports locally.
///
/// A sweep always takes this lock *before* the repo's own, never the other
/// way round, so the two can't cycle.
pub(crate) fn sweep_lock_key(uid: &Uid) -> String {
    format!("mirror-sweep/{uid}")
}

/// Syncs every enabled mirror of one repo, one at a time, in
/// [`sort_by_sync_priority`] order — mirrors are
/// independent of each other, so one failing must never block the others
/// (log-and-continue, same resilience `mirror::gc::sweep_once` and the
/// other periodic sweeps already establish for their own per-item sweeps).
///
/// Sequential on purpose, not a bounded fan-out: every [`sync_mirror_once`]
/// holds this repo's own lock (`AppContext::open_mirror`) for its whole
/// git-side sweep, so concurrent mirrors of the *same* repo can only queue
/// behind each other anyway — a concurrency bound here would buy nothing
/// but the illusion of parallelism.
///
/// Shared by the pre-serve hook and the periodic tick, so `trigger` is what
/// tells the two apart; see [`SyncTrigger`] for what each may do. Nobody asked
/// for either, so neither syncs anything on a backup's replica
/// ([`replica_mark`]); [`sync_one_mirror_now`] does. Nor do they while
/// another server on the same bucket is at this repo's mirrors
/// ([`sweep_lease`]), or once this one has been withdrawn to be replaced.
///
/// # Errors
///
/// The replica mark, the repo's config, its list of mirrors or its lease
/// can't be read.
pub async fn sync_repo_mirrors(ctx: &AppContext, resolved: &ResolvedRepo, trigger: SyncTrigger) -> Result<()> {
    if replica_mark::is_replica(ctx.backend().as_ref()).await? {
        debug!(repo = %resolved.uid, ?trigger, "mirrors not synced: this bucket is a backup's replica");
        return Ok(());
    }
    // From the moment the proxy is told to stop routing here, the instance
    // taking over is the one that syncs.
    if ctx.shutdown.is_withdrawn() {
        return Ok(());
    }
    let _sweep_guard = ctx.locks.lock(&sweep_lock_key(&resolved.uid)).await;
    // A soft-deleted repo is unreachable over ssh/http but still sits in
    // the `mirrors-enabled` index, so only this sweep could still reach it
    // — and pushing its refs to a third party after its owner deleted it is
    // the last thing deleting a repo should mean. `mirror::policy` covers
    // the pull direction (it refuses to write into a deleted repo); this is
    // the other half.
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    if config.deleted_at.is_some() {
        return Ok(());
    }
    let mut mirrors = crate::domain::list(ctx, &resolved.uid).await?;
    // Every repo served comes through here and most have no mirror: those
    // must not pay for a lease.
    if !mirrors.iter().any(|mirror| mirror.enabled) {
        return Ok(());
    }
    let Some(lease) = sweep_lease::try_take(ctx, &resolved.uid).await? else {
        debug!(repo = %resolved.uid, ?trigger, "mirrors not synced: another instance on this bucket is syncing them");
        return Ok(());
    };
    sort_by_sync_priority(&mut mirrors);
    if lease
        .run(sync_listed_mirrors(ctx, resolved, mirrors, trigger))
        .await
        .is_none()
    {
        warn!(repo = %resolved.uid, ?trigger, "mirror sync cut: its lease was lost to another instance");
    }
    Ok(())
}

/// [`sync_repo_mirrors`]'s pass over `mirrors`, already in sync order. The
/// caller holds the repo's sweep lock and its lease.
async fn sync_listed_mirrors(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirrors: Vec<access::ExternalMirror>,
    trigger: SyncTrigger,
) {
    for listed in mirrors {
        if ctx.shutdown.is_draining() {
            break;
        }
        // Read again now that the ones before it are done: syncing one mirror
        // can correct what every other last synced, and running from the copy
        // listed above would take a ref the other took back for one deleted
        // here.
        let mirror = match crate::domain::get(ctx, &resolved.uid, &listed.id).await {
            Ok(Some((mirror, _etag))) if mirror.enabled => mirror,
            Ok(_) => continue,
            Err(e) => {
                let error = redacted(&e, &listed);
                warn!(repo = %resolved.uid, mirror = %listed.id, %error, "couldn't read the mirror, not synced");
                continue;
            }
        };
        sync_phases(ctx, resolved, &mirror, trigger).await;
    }
}

/// Runs every phase of one mirror and records how it went on the mirror.
/// Returns what failed first, without the token. The caller holds the repo's
/// sweep lock and its lease.
///
/// One phase's failure doesn't hold back the next: a branch that stays
/// diverged would otherwise keep a release from ever syncing. The forge's rate
/// limit in the MR phase does hold back the releases, whatever `trigger`: both
/// ask the same API with the same token.
async fn sync_phases(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    trigger: SyncTrigger,
) -> Option<String> {
    let refs = sync_mirror_once(ctx, resolved, mirror, trigger).await;
    let refs_synced = refs.is_ok();
    // The text for `last_error`, and the notice when it is no failure.
    let (mut failure, deletions_spent) = match refs {
        // A per-ref failure never makes this an `Err` — see
        // [`SyncReport`] — so the report is where "the sweep ran but
        // nothing moved" has to be read off.
        Ok(report) => (report.outcome(), report.deletions_spent()),
        Err(e) => {
            let error = redacted(&e, mirror);
            warn!(repo = %resolved.uid, mirror = %mirror.id, label = ?mirror.label, %error, "mirror sync failed");
            (Some((error, None)), u32::MAX)
        }
    };
    // Track B, opt-in: MR discovery assumes Track A's own ref sync
    // right above already pulled every MR's head/base branch locally,
    // so this always runs after, never in parallel with it.
    // Not gated on `trigger`: it creates, edits, closes and marks merged
    // MR records but never moves or deletes a git ref, so it is not one
    // of the phases `SyncTrigger::PreServe` excludes.
    let mut rate_limited = false;
    if mirror.sync_merge_requests
        && let Err(e) = crate::mr_sync::sync_merge_requests_once(ctx, resolved, mirror, trigger).await
    {
        let limit = limited_until(&e);
        rate_limited = limit.is_some();
        let error = redacted(&e, mirror);
        warn!(repo = %resolved.uid, mirror = %mirror.id, label = ?mirror.label, %error, "MR sync failed");
        // Only if the ref sync above didn't already fail: that one is
        // the more fundamental failure, and it's usually the cause of
        // this one rather than a second, separate problem.
        failure.get_or_insert((error, limit.map(SyncNotice::rate_limited)));
    }
    if mirror.sync_releases && trigger.may_change_history_or_delete() && !rate_limited {
        match crate::releases::sync_releases_once(ctx, resolved, mirror, trigger, deletions_spent).await {
            Ok(report) => {
                if let Some(outcome) = report.outcome() {
                    failure.get_or_insert(outcome);
                }
            }
            Err(e) => {
                let error = redacted(&e, mirror);
                warn!(repo = %resolved.uid, mirror = %mirror.id, label = ?mirror.label, %error, "release sync failed");
                failure.get_or_insert((error, None));
            }
        }
    }
    if refs_synced {
        allow_deletions_from_now_on(ctx, &resolved.uid, mirror, trigger).await;
    }
    let (failure, notice) = match failure {
        Some((error, notice)) => (
            Some(crate::git_remote::redact_secrets(&error, &[mirror.token.expose()])),
            notice,
        ),
        None => (None, None),
    };
    record_sync_outcome(ctx, &resolved.uid, &mirror.id, failure.clone(), notice).await;
    failure
}

/// The order [`sync_repo_mirrors`] syncs one repo's mirrors in: highest
/// `sync_priority` first, equal priorities by id, so the order never depends
/// on labels or listing order. Each mirror's sync sees what the ones before
/// it pulled, so where two mirrors disagree about a ref, the higher one's
/// view lands here first and the lower one is compared against it.
pub fn sort_by_sync_priority(mirrors: &mut [access::ExternalMirror]) {
    mirrors.sort_by(|a, b| b.sync_priority.0.cmp(&a.sync_priority.0).then_with(|| a.id.cmp(&b.id)));
}

/// Persists a whole-mirror sync outcome to
/// [`access::ExternalMirror::last_error`] — `None` clears it, so a mirror
/// that recovers stops showing a stale failure.
///
/// Best-effort by design, and the only reason this isn't inlined at the two
/// call sites: it runs on the error path of a sync that is itself
/// best-effort, so failing to *record* a failure must not escalate into
/// aborting the sweep over the remaining mirrors.
async fn record_sync_outcome(
    ctx: &AppContext,
    uid: &Uid,
    mirror_id: &str,
    failure: Option<String>,
    notice: Option<SyncNotice>,
) {
    let backend = ctx.backend();
    if let Err(e) = access::set_mirror_outcome(backend.as_ref(), &ctx.cipher, uid, mirror_id, failure, notice).await {
        warn!(repo = %uid, mirror = %mirror_id, error = %format!("{e:#}"), "couldn't record sync status");
    }
}

/// `e`'s whole chain with `mirror`'s credential taken out, for a log line or
/// an error handed back to a user. git's own errors already come without a
/// credentialed URL, but the far side's text inside them (a `remote:` line,
/// an API error body) is whatever the forge chose to send.
pub(crate) fn redacted(e: &anyhow::Error, mirror: &access::ExternalMirror) -> String {
    crate::git_remote::redact_secrets(&format!("{e:#}"), &[mirror.token.expose()])
}

/// The interactive "sync now" button's real work — unlike
/// [`sync_repo_mirrors`]'s tick (which must never abort just because one
/// mirror failed, and only logs to stderr where a web click can never see
/// it), this syncs exactly the one mirror a user clicked and surfaces
/// whatever `Err` it hits straight back to them instead of swallowing it.
///
/// Only `mirror`'s id is used: the mirror synced is the stored one as it is
/// once every sync before this one is done, which may have changed it.
///
/// # Errors
///
/// The mirror is gone, its sync failed as a whole or for some ref, or another
/// server on the same bucket kept this repo's mirrors to itself
/// ([`sweep_lease`]).
pub async fn sync_one_mirror_now(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
) -> Result<()> {
    // Same exclusion the periodic/pre-serve sweep takes (see
    // [`sweep_lock_key`]): a click landing while one of those runs must
    // queue behind it, not sync the same mirror alongside it.
    let _sweep_guard = ctx.locks.lock(&sweep_lock_key(&resolved.uid)).await;
    let lease = sweep_lease::take(ctx, &resolved.uid).await?;
    match lease.run(sync_stored_mirror_now(ctx, resolved, &mirror.id)).await {
        Some(outcome) => outcome,
        None => bail!(sweep_lease::LOST),
    }
}

/// [`sync_one_mirror_now`] once it is this caller's turn: it holds the repo's
/// sweep lock and its lease.
async fn sync_stored_mirror_now(ctx: &AppContext, resolved: &ResolvedRepo, mirror_id: &str) -> Result<()> {
    let Some((mirror, _etag)) = crate::domain::get(ctx, &resolved.uid, mirror_id).await? else {
        bail!("no such external mirror: {mirror_id}");
    };
    // A ref that failed to push is exactly what this click needs to hear about,
    // and so is anything else that kept a phase from its end.
    match sync_phases(ctx, resolved, &mirror, SyncTrigger::Manual).await {
        Some(failure) => bail!("{failure}"),
        None => Ok(()),
    }
}

/// What one mirror's ref sweep actually did.
///
/// [`sync_mirror_once`] can't report this by returning `Err`: refs are
/// independent, so one failing must never abort the rest — every per-ref
/// outcome is recorded and the sweep runs to the end. Handing the outcomes
/// back instead of only writing them to each ref's own
/// [`RefSyncStatus`] is what lets a caller tell "nothing to do" apart from
/// "every push was rejected", which otherwise both came back as a bare
/// `Ok(())` — and made the interactive "sync now" click report success
/// while nothing moved.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub pushed: usize,
    pub pulled: usize,
    /// Refs left as they are on both sides because they disagree and no
    /// rule here may settle it: branches that moved on both sides with
    /// neither an ancestor of the other, and tags that point elsewhere on one
    /// side and may not be moved (`access::ExternalMirror::ref_status_reasons`
    /// says why).
    pub diverged: Vec<String>,
    /// Refs deleted on one side, left alone on the other. Tracked apart
    /// from `diverged` precisely so [`Self::failure_summary`] ignores them:
    /// somebody deleting a branch is a normal thing to do, and counting it
    /// as a failure left the mirror permanently red — and every "sync now"
    /// click reporting an error — until the other side was deleted too.
    pub deleted: Vec<String>,
    /// `(ref name, error)`, in sweep order. A pull that failed to be written
    /// comes after the rest, since pulls are written together at the end.
    /// Already redacted: every git call that takes a credentialed URL redacts
    /// its own `Err`.
    pub errors: Vec<(String, String)>,
    /// Refs deleted this run on the side that still had them (#258), each
    /// with a record that can restore it (`deletion::PendingStatus::Applied`).
    pub deletions_applied: Vec<String>,
    /// Refs whose deletion waits for a user's approval (`Confirm`). Not a
    /// failure: the mirror is doing what it was told.
    pub deletions_pending: Vec<String>,
    /// Why this run applied no deletion at all: a circuit breaker tripped
    /// (the message names every deletion it held back), or the deletion
    /// phase couldn't read what it needs. A failure, so the mirror's
    /// `last_error` says it.
    pub deletions_blocked: Option<String>,
    /// Which breaker [`Self::deletions_blocked`] is about; `None` when the
    /// deletion phase failed.
    pub deletions_notice: Option<SyncNotice>,
    /// Diverged refs the mirror's conflict level settled this run (#298),
    /// each with a restorable `force::ForcedOverwrite` record.
    pub resolved: Vec<String>,
    /// Diverged refs a conflict level would have settled, held back because
    /// the mirror reached `force::MAX_FORCES_PER_WINDOW`. Also in
    /// `diverged`; a failure, so `last_error` names them.
    pub resolutions_capped: Vec<String>,
    /// Refs in sync that the mirror's full record has no room to say so of. A
    /// failure, though nothing is wrong with them yet: one deleted on one side
    /// later is taken for new on the other, and comes back.
    pub unrecorded: Vec<String>,
}

impl SyncReport {
    /// How much of the mirror's per-run deletion cap this run's ref phase
    /// used, for the release phase that shares it.
    pub fn deletions_spent(&self) -> u32 {
        u32::try_from(self.deletions_applied.len()).unwrap_or(u32::MAX)
    }

    /// One line naming what didn't sync, or `None` if everything the sweep
    /// planned actually landed. A diverged ref counts: the caller asked for
    /// a sync and that ref didn't get one, whatever the reason. So do
    /// deletions a circuit breaker held back, conflict resolutions the
    /// force cap held back and refs the mirror's record has no room for, after
    /// any ref that failed; deletions waiting for
    /// approval don't.
    pub fn failure_summary(&self) -> Option<String> {
        self.outcome().map(|(text, _)| text)
    }

    /// [`Self::failure_summary`] with the notice of one that is no failure.
    pub(crate) fn outcome(&self) -> Option<(String, Option<SyncNotice>)> {
        if let Some((ref_name, error)) = self.errors.first() {
            let more = match self.errors.len() {
                1 => String::new(),
                n => format!(" (and {} more ref(s) failed)", n - 1),
            };
            return Some((format!("{ref_name}: {error}{more}"), None));
        }
        if let Some(blocked) = &self.deletions_blocked {
            return Some((blocked.clone(), self.deletions_notice.clone()));
        }
        if !self.resolutions_capped.is_empty() {
            let text = format!(
                "automatic conflict resolution held back: this mirror already forced {} refs in the last 24 hours; still diverged: {}",
                crate::force::MAX_FORCES_PER_WINDOW,
                self.resolutions_capped.join(", ")
            );
            let refs = self.resolutions_capped.iter().cloned().collect();
            return Some((text, Some(SyncNotice::ResolutionsCapped { refs })));
        }
        // Before the diverged refs, which have a status of their own to show.
        if !self.unrecorded.is_empty() {
            let text = format!(
                "the mirror's record is full: {} synced ref(s) don't fit in it, and one deleted on one side may come back from the other; leave them out with the branch or tag patterns, or delete refs no longer needed on both sides: {}",
                self.unrecorded.len(),
                self.unrecorded.join(", ")
            );
            return Some((text, Some(SyncNotice::refs_unrecorded(&self.unrecorded))));
        }
        if self.diverged.is_empty() {
            return None;
        }
        let text = format!(
            "diverged, not synced (neither side is an ancestor of the other, or a tag points elsewhere): {}",
            self.diverged.join(", ")
        );
        let refs = self.diverged.iter().cloned().collect();
        Some((text, Some(SyncNotice::Diverged { refs })))
    }
}

/// What one ref should do this tick, decided by [`plan_ref_sync`] before any
/// git subprocess runs.
#[derive(Debug)]
enum RefAction {
    /// Already matches `last_synced` (or both sides already agree and this
    /// is the very first tick that's noticed) — just (re)record it.
    Record(String),
    Push(String),
    Pull(String),
    /// A tag that moved here while the forge still holds `lease`, its
    /// `last_synced` sha: moved there too, with a lease on that sha.
    MoveRemote {
        lease: String,
        to: String,
    },
    /// A tag that moved on the forge while this repo still holds `lease`, its
    /// `last_synced` sha: moved here too, if the manifest still holds it.
    MoveLocal {
        lease: String,
        to: String,
    },
    /// Left as it is on both sides, with the reason when the bare status
    /// can't tell it apart from two branches that both moved.
    Diverged(Option<RefStatusReason>),
    /// The ref exists on exactly one side *and* this mirror has a
    /// `last_synced` sha for it, so it once existed on both: somebody
    /// deleted it. Never re-created from the surviving side — that would
    /// silently undo the deletion on the next tick, forever. Propagating it
    /// is `deletion::run_deletions`, which runs before the ref loop; what
    /// reaches this action is a deletion left alone this run.
    DeletedOneSide,
}

/// Which rules [`plan_ref_sync`] applies to a ref whose two sides differ.
#[derive(Debug, Clone, Copy)]
enum RefClass {
    Branch,
    /// `may_move`: the mirror has `move_tags` on, the tag isn't protected
    /// and the trigger may change history. The direction is checked apart.
    Tag {
        may_move: bool,
    },
}

/// The three-way comparison itself: `local`/`remote` are this ref's current
/// sha on each side (`None` = ref doesn't exist there), `last_synced` the
/// last sha this mirror recorded for it. Async only because the one case
/// where both sides moved needs a real `gitquarry_core::git::is_ancestor`
/// call — every other branch is a pure lookup.
///
/// - Present on one side only, with a `last_synced` sha: it existed on
///   both once, so this is a deletion — [`RefAction::DeletedOneSide`],
///   never re-created from the surviving side.
/// - Local only, never synced: push (new local ref) if the direction allows it.
/// - Remote only, never synced: pull (new remote ref) if the direction allows it.
/// - Same sha: nothing to move, just make sure it's recorded.
/// - Different shas, a branch: fast-forward whichever side is behind, via
///   `is_ancestor` — regardless of which one moved since `last_synced`, so
///   a rewound side is never replayed onto the other. Neither is an
///   ancestor of the other → [`RefAction::Diverged`], never forced.
/// - Different shas, a tag: see [`plan_moved_tag`].
async fn plan_ref_sync(
    bare_repo: &std::path::Path,
    local: Option<&str>,
    remote: Option<&str>,
    last_synced: Option<&str>,
    direction: access::SyncDirection,
    class: RefClass,
) -> Result<Option<RefAction>> {
    Ok(match (local, remote) {
        (Some(_), None) | (None, Some(_)) if last_synced.is_some() => Some(RefAction::DeletedOneSide),
        (Some(l), None) => direction.allows_push().then(|| RefAction::Push(l.to_string())),
        (None, Some(r)) => direction.allows_pull().then(|| RefAction::Pull(r.to_string())),
        (None, None) => None,
        (Some(l), Some(r)) if l == r => (last_synced != Some(l)).then(|| RefAction::Record(l.to_string())),
        (Some(l), Some(r)) => match class {
            RefClass::Tag { may_move } => {
                Some(plan_moved_tag(bare_repo, l, r, last_synced, direction, may_move).await?)
            }
            RefClass::Branch => fast_forward(bare_repo, l, r, direction).await?,
        },
    })
}

/// A tag at a different object on each side. Never ordered by ancestry: a tag
/// names one object, so any other object under it is a move, even the same
/// commit tagged again with a new tag object, which ancestry would take for a
/// fast-forward and either pull silently or, push-only, never sync at all.
///
/// - Either side on a tree or a blob: [`RefStatusReason::NotACommit`]. The
///   ids are all that can be compared, since `merge-base` refuses anything
///   but commits.
/// - Exactly one side moved, the other still at `last_synced`: the
///   stationary side is moved to match when `may_move` and the direction
///   writes that side, with `last_synced` as the lease.
/// - Anything else is [`RefStatusReason::TagMoved`]: a move that isn't
///   allowed, both sides moved, or no `last_synced` to tell which one did.
///   Settling those is #298's conflict levels, never this sweep.
async fn plan_moved_tag(
    bare_repo: &Path,
    local: &str,
    remote: &str,
    last_synced: Option<&str>,
    direction: access::SyncDirection,
    may_move: bool,
) -> Result<RefAction> {
    if !(peels_to_commit(bare_repo, local).await? && peels_to_commit(bare_repo, remote).await?) {
        return Ok(RefAction::Diverged(Some(RefStatusReason::NotACommit)));
    }
    Ok(match last_synced {
        Some(synced) if synced == remote && may_move && direction.allows_push() => RefAction::MoveRemote {
            lease: synced.to_string(),
            to: local.to_string(),
        },
        Some(synced) if synced == local && may_move && direction.allows_pull() => RefAction::MoveLocal {
            lease: synced.to_string(),
            to: remote.to_string(),
        },
        _ => RefAction::Diverged(Some(RefStatusReason::TagMoved)),
    })
}

/// Two different commits on the two sides of one ref: whichever is behind is
/// fast-forwarded, if the direction allows writing it.
///
/// Ancestry decides, never "which side moved since `last_synced`": a side
/// that moved backwards (a force-push on the external forge, a local history
/// rewrite) is *not* something to replay onto the other side just because
/// the other one sat still. Only a genuine fast-forward syncs; anything else
/// is a divergence.
async fn fast_forward(
    bare_repo: &Path,
    local: &str,
    remote: &str,
    direction: access::SyncDirection,
) -> Result<Option<RefAction>> {
    Ok(if gitquarry_core::git::is_ancestor(bare_repo, local, remote).await? {
        direction.allows_pull().then(|| RefAction::Pull(remote.to_string()))
    } else if gitquarry_core::git::is_ancestor(bare_repo, remote, local).await? {
        direction.allows_push().then(|| RefAction::Push(local.to_string()))
    } else {
        Some(RefAction::Diverged(None))
    })
}

/// Refuses `new_sha` for `ref_name` unless this repo's own push policy would
/// have let a push write it (see the gate's construction in
/// [`sync_mirror_once`]). `gate` is `None` only for a mirror that can't pull.
async fn check_inbound(
    gate: Option<&Result<gitquarry_core::mirror::policy::InboundGate, String>>,
    ctx: &AppContext,
    bare_repo: &Path,
    ref_name: &str,
    local_sha: Option<&str>,
    new_sha: &str,
) -> Result<()> {
    match gate {
        Some(Ok(gate)) => {
            if let Some(reason) = gate.check(ctx, bare_repo, ref_name, local_sha, new_sha).await? {
                bail!("refused by this repo's own policy: {reason}");
            }
            Ok(())
        }
        Some(Err(e)) => bail!("couldn't read this repo's own policy, refusing the pull: {e}"),
        // Unreachable: a mirror that can't pull never plans a write here.
        // Refusing rather than assuming keeps that an invariant instead of a
        // comment.
        None => bail!("a mirror that can't pull tried to"),
    }
}

/// Records what became of a ref this sweep tried to sync: `outcome` is the
/// sha both sides hold now, or why they don't.
fn record_outcome(changes: &mut RefChanges, ref_name: &str, outcome: Result<String>, report: &mut SyncReport) {
    match outcome {
        Ok(sha) => changes.synced(ref_name, &sha),
        Err(e) => record_error(changes, ref_name, e.to_string(), report),
    }
}

fn record_error(changes: &mut RefChanges, ref_name: &str, error: String, report: &mut SyncReport) {
    changes.status(ref_name, RefSyncStatus::Error(error.clone()), None);
    report.errors.push((ref_name.to_string(), error));
}

/// Logged, not propagated: the refs themselves did sync. Losing the
/// bookkeeping only has the next run compare and record them again. What the
/// record had no room for goes to [`SyncReport::unrecorded`].
async fn write_ref_state(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    changes: &RefChanges,
    report: &mut SyncReport,
) {
    match changes.write(ctx, &resolved.uid, &mirror.id).await {
        Ok(unrecorded) => report.unrecorded.extend(unrecorded),
        Err(e) => {
            warn!(repo = %resolved.uid, mirror = %mirror.id, error = %format!("{e:#}"), "couldn't record the refs' state");
        }
    }
}

/// Writes the refs the loop decided to pull, then brings the served mirror in
/// line. The manifest goes first: a ref moved here and not there would look
/// in sync to the next run, which would then record it and never write it.
/// Returns each ref with the sha it holds now, or why it wasn't pulled.
async fn apply_pulls(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    bare_repo: &Path,
    pulls: &[PulledRef],
    default_branch: Option<&str>,
    moved_tags: &BTreeSet<String>,
) -> Vec<(String, Result<String>)> {
    if pulls.is_empty() {
        return Vec::new();
    }
    let mut results = Vec::with_capacity(pulls.len());
    let outcomes = persist_pulled_refs(ctx, resolved, bare_repo, pulls, default_branch).await;
    for (pull, outcome) in pulls.iter().zip(outcomes) {
        let PulledRef {
            ref_name,
            sha,
            expected,
        } = pull;
        if let Ok(persisted) = outcome {
            // Logged: the manifest is what every reader goes by, and the next
            // `open_mirror` applies it.
            if let Err(e) = gitquarry_core::git::update_ref(bare_repo, ref_name, sha).await {
                warn!(repo = %resolved.uid, ref_name, error = %format!("{e:#}"), "pulled into the manifest, not yet into the bare repo");
            }
            if persisted == Persisted::Written
                && moved_tags.contains(ref_name)
                && let Some(old) = expected
            {
                audit_ref_move(ctx, resolved, mirror, "local", ref_name, old, sha).await;
            }
        }
        let outcome = outcome.map(|_| sha.clone()).map_err(anyhow::Error::msg);
        results.push((ref_name.clone(), outcome));
    }
    results
}

/// Syncs every ref of one mirror against its `last_synced` memory and the
/// external side's own current state — push/pull/fast-forward per
/// [`plan_ref_sync`], never forcing a genuine divergence. One ref failing (a
/// bad credential, a rejected non-fast-forward on the remote side, a git
/// error mid-fetch, ...) only marks that ref [`RefSyncStatus::Error`] and
/// moves on — never aborts the rest of this mirror's refs, same
/// log-and-continue discipline [`sync_repo_mirrors`] applies one level up
/// for mirrors themselves.
///
/// Moving a tag (`move_tags`), propagating a deletion (`deletions`) and
/// resolving a divergence by the mirror's conflict level (`on_diverge`) are
/// the steps that `trigger` can forbid: under [`SyncTrigger::PreServe`] a
/// moved tag is reported, never moved, a deletion is left alone and a
/// diverged ref is only reported. The release phase still to come (#266)
/// branches on it the same way.
///
/// A mirror whose `deletions_ready` is still `false` propagates no deletion,
/// and forgets the refs missing here ([`forget_refs_missing_here`]). The
/// caller sets it once the run is over ([`allow_deletions_from_now_on`]).
///
/// Under [`SyncTrigger::Sweep`] and [`SyncTrigger::Manual`] a diverged branch
/// or tag whose class level isn't `Manual` is forced after the ref loop,
/// through `crate::force`'s checks, record, lease and audit (see
/// `crate::conflict`), with the repo's own lock released first. The caller
/// holds the repo's sweep lock and read `mirror` under it, as
/// [`sync_repo_mirrors`] and [`sync_one_mirror_now`] do: another mirror's sync
/// may correct this one's `last_synced`.
pub async fn sync_mirror_once(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    trigger: SyncTrigger,
) -> Result<SyncReport> {
    debug!(repo = %resolved.uid, mirror = %mirror.id, ?trigger, "mirror ref sync");
    let mut report = SyncReport::default();
    // The sync edge of the instance's host allowlist. `domain::create`/
    // `update` already refuse a host that isn't listed, but this is what
    // makes an admin *narrowing* the list bite: a mirror stored while its
    // host was allowed stops syncing here rather than carrying on because
    // it slipped in before the policy changed.
    let (settings, _etag) =
        gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    crate::validate::check_host_allowed(&mirror.remote_url, &crate::validate::effective_allowed_hosts(&settings))?;
    // The plain stored URL: the token rides in `git`'s environment instead
    // of its argv or this string — see `git_remote::TOKEN_ENV`.
    let url = mirror.remote_url.clone();
    let token = mirror.token.expose().to_string();
    // Before `open_mirror`, deliberately: this is the one round trip that
    // needs no local repo at all, and it's the one most likely to be slow
    // (an unreachable or throttling forge). Taking the repo's lock first
    // would make every clone and push of this repo wait behind it.
    let mut remote_refs = crate::git_remote::ls_remote_refs(&url, &token).await?;
    let first_deleting_run = is_first_deleting_run(mirror, trigger);
    let default_branch = default_branch_to_pull(resolved, mirror, &remote_refs).await?;
    let prefetch = prefetch_remote_objects(
        ctx,
        resolved,
        mirror,
        &remote_refs,
        default_branch.as_deref(),
        first_deleting_run,
    )
    .await?;

    let (local_mirror, synced_to) = ctx.open_mirror_with_manifest(resolved).await?;
    let bare_repo = &local_mirror.path;
    let fetch_error = prefetch.adopt_into(bare_repo).await;
    let unsaved = take_back_unsaved_refs(ctx, resolved, mirror, bare_repo, &synced_to, &remote_refs).await?;
    let mirror = unsaved.corrected.as_ref().unwrap_or(mirror);
    let mut local_refs = crate::git_remote::list_refs_with_sha(bare_repo).await?;
    // This repo has these refs, but not where the plan looks for them: one that
    // is missing there would be taken for deleted here, and deleted on the
    // forge, or for new on the forge, and overwritten here.
    let mut refused = gitquarry_core::mirror::refused_refs(bare_repo).await?;
    let without_missing = match first_deleting_run {
        true => Some(forget_refs_missing_here(ctx, resolved, mirror, &local_refs, &refused).await?),
        false => None,
    };
    let mirror = without_missing.as_ref().unwrap_or(mirror);
    refused.retain(|r| crate::deletion::in_scope(mirror, &r.name));
    for r in &refused {
        local_refs.remove(&r.name);
        remote_refs.remove(&r.name);
    }
    let missing = gitquarry_core::git::missing_objects(
        bare_repo,
        remote_refs.iter().filter_map(|(name, sha)| {
            needs_remote_objects(
                local_refs.get(name).map(String::as_str),
                Some(sha),
                mirror.last_synced.get(name).map(String::as_str),
                mirror.direction,
            )
            .then_some(sha.as_str())
        }),
    )
    .await?;
    // A pulled ref lands in S3 without ever passing through
    // `git receive-pack`, so the repo's own push policy (protected refs,
    // required signatures, blob ceiling, owner quota) has to be applied
    // here or not at all. Loaded once per sweep, and only for a mirror
    // that can actually pull: a push-only one never writes anything local.
    // Kept as a `Result`, not `?`-ed: a config or manifest read failing is
    // a reason to refuse *pulls* (they're what needs the policy), never a
    // reason to abandon this mirror's pushes along with them.
    let gate = match mirror.direction.allows_pull() {
        true => Some(
            gitquarry_core::mirror::policy::InboundGate::load(ctx, resolved)
                .await
                .map_err(|e| format!("{e:#}")),
        ),
        false => None,
    };
    // `Some` (the repo's protected tags, which are never moved) only when
    // this run may move a tag at all. A config read failing moves no tag:
    // each is reported as moved instead, the side that overwrites nothing.
    let protected_tags = match mirror.move_tags && trigger.may_change_history_or_delete() {
        true => match resolved.remote.get_repo_config().await {
            Ok((config, _etag)) => Some(config.protected_tags),
            Err(e) => {
                let error = format!("{e:#}");
                warn!(repo = %resolved.uid, mirror = %mirror.id, %error, "couldn't read protected tags, moving no tag");
                None
            }
        },
        false => None,
    };
    // `last_synced` too, so a ref gone from both sides still gets a pass
    // and its stale entry is dropped instead of lingering forever. A ref
    // outside `branch_patterns`/`tag_patterns` is dropped before that: its
    // entries, if any, stay exactly as they are.
    let ref_names: BTreeSet<String> = local_refs
        .keys()
        .chain(remote_refs.keys())
        .chain(mirror.last_synced.keys())
        .filter(|name| crate::deletion::in_scope(mirror, name))
        .cloned()
        .collect();

    // Deletions first, so the loop below sees which refs they settled. `Off`
    // skips the phase altogether: no extra read, no reason, exactly the
    // behaviour from before deletions could be propagated.
    let mut changes = CutSafe::new(ctx, resolved, mirror);
    let mut deletion_reasons = BTreeMap::new();
    let mut settled = BTreeSet::new();
    for r in refused {
        let error = format!(
            "not synced: git refuses to write this ref at {}, which this repo has",
            r.sha
        );
        record_error(&mut changes, &r.name, error, &mut report);
        settled.insert(r.name);
    }
    if trigger.may_change_history_or_delete() && mirror.deletions != access::RefDeletionMode::Off && !first_deleting_run
    {
        match crate::deletion::run_deletions(
            ctx,
            resolved,
            mirror,
            bare_repo,
            &local_refs,
            &remote_refs,
            gate.as_ref(),
        )
        .await
        {
            Ok(run) => {
                for (ref_name, error) in run.failed {
                    record_error(&mut changes, &ref_name, error, &mut report);
                    settled.insert(ref_name);
                }
                settled.extend(run.applied.iter().cloned());
                report.deletions_applied = run.applied;
                report.deletions_pending = run.pending;
                report.deletions_blocked = run.blocked;
                report.deletions_notice = run.notice;
                deletion_reasons = run.reasons;
            }
            Err(e) => {
                let error = redacted(&e, mirror);
                warn!(repo = %resolved.uid, mirror = %mirror.id, %error, "deletion phase failed, nothing deleted");
                report.deletions_blocked = Some(format!("deletions not applied this run: {error}"));
            }
        }
    }

    // Settled after the loop, once the repo's lock is released: a force
    // opens its own workspace over the served mirror and takes that lock
    // shared.
    let mut to_resolve = Vec::new();
    // Written together after the loop, see `pulled_refs`.
    let mut pulls = Vec::new();
    let mut moved_tags = BTreeSet::new();
    for ref_name in ref_names {
        if settled.contains(&ref_name) {
            continue;
        }
        let local_sha = local_refs.get(&ref_name).map(String::as_str);
        let remote_sha = remote_refs.get(&ref_name).map(String::as_str);
        let last_synced = mirror.last_synced.get(&ref_name).map(String::as_str);

        if local_sha.is_none() && remote_sha.is_none() {
            changes.forget(&ref_name);
            continue;
        }

        // Every ref whose objects the plan needs was fetched before the
        // repo's lock was taken (`prefetch_remote_objects`); one still
        // missing here was left out of that fetch or lost with it.
        let tag = ref_name.starts_with("refs/tags/");
        if needs_remote_objects(local_sha, remote_sha, last_synced, mirror.direction)
            && remote_sha.is_some_and(|sha| missing.contains(sha))
        {
            if !mirror.direction.allows_pull() {
                // Nothing is fetched for a mirror that can't pull. A remote
                // sha this repo doesn't hold can't be an ancestor of the
                // local one, so no push of it would fast-forward. Not a
                // conflict candidate: without the remote's objects, a remote
                // that is merely ahead can't be told from a divergence, and
                // forcing the first would throw its commits away.
                let reason = tag.then_some(RefStatusReason::TagMoved);
                changes.status(&ref_name, RefSyncStatus::Diverged, reason);
                report.diverged.push(ref_name.clone());
                continue;
            }
            if prefetch.deferred.contains(&ref_name) {
                // No status: the refs past the cap are the ones a remote with
                // thousands of new refs makes plentiful, and their messages
                // would crowd synced refs out of the mirror's record. The next
                // run fetches them.
                report.errors.push((
                    ref_name.clone(),
                    format!("deferred to the next run: more than {MAX_FETCH_REFS_PER_SWEEP} refs needed objects"),
                ));
                continue;
            }
            let error = fetch_error
                .as_deref()
                .unwrap_or("the remote's objects for this ref weren't fetched")
                .to_string();
            record_error(&mut changes, &ref_name, error, &mut report);
            continue;
        }

        if unsaved.left.contains(&ref_name) {
            // Only a pull could settle it, and it would drop the commits only
            // the served mirror has.
            if mirror.direction.allows_pull() && remote_sha.is_some_and(|sha| local_sha != Some(sha)) {
                let reason = tag.then_some(RefStatusReason::TagMoved);
                changes.status(&ref_name, RefSyncStatus::Diverged, reason);
                report.diverged.push(ref_name);
            }
            continue;
        }

        let class = match ref_name.strip_prefix("refs/tags/") {
            Some(tag) => RefClass::Tag {
                may_move: protected_tags
                    .as_ref()
                    .is_some_and(|protected| !protected.contains(tag)),
            },
            None => RefClass::Branch,
        };
        let action = match plan_ref_sync(bare_repo, local_sha, remote_sha, last_synced, mirror.direction, class).await {
            Ok(action) => action,
            Err(e) => {
                record_error(&mut changes, &ref_name, e.to_string(), &mut report);
                continue;
            }
        };

        let outcome = match action {
            // Back at what was last synced after a divergence or an error:
            // there is nothing to move, but a status left standing would hold
            // the tag's release back for good.
            None if let Some(sha) = local_sha
                && remote_sha == Some(sha)
                && mirror
                    .ref_status
                    .get(&ref_name)
                    .is_some_and(|s| *s != RefSyncStatus::InSync) =>
            {
                Ok(sha.to_string())
            }
            None => continue,
            Some(RefAction::Record(sha)) => Ok(sha),
            Some(RefAction::Push(sha)) => crate::git_remote::push_to_remote_url(
                bare_repo,
                &url,
                &token,
                &[format!("{ref_name}:{ref_name}")],
                ctx.mirror_pack_memory,
            )
            .await
            .inspect(|()| report.pushed += 1)
            .map(|()| sha),
            Some(RefAction::Pull(sha)) => {
                let allowed = async {
                    check_inbound(gate.as_ref(), ctx, bare_repo, &ref_name, local_sha, &sha).await?;
                    crate::git_remote::check_ref_update(bare_repo, &ref_name, &sha).await
                }
                .await;
                match allowed {
                    Ok(()) => {
                        pulls.push(PulledRef {
                            ref_name,
                            sha,
                            expected: local_sha.map(str::to_string),
                        });
                        continue;
                    }
                    Err(e) => Err(e),
                }
            }
            Some(RefAction::MoveRemote { lease, to }) => {
                let pushed = crate::git_remote::push_atomic_with_leases(
                    bare_repo,
                    &url,
                    &token,
                    &[(ref_name.clone(), lease.clone())],
                    &[format!("{ref_name}:{ref_name}")],
                    ctx.mirror_pack_memory,
                )
                .await;
                if pushed.is_ok() {
                    report.pushed += 1;
                    audit_ref_move(ctx, resolved, mirror, "remote", &ref_name, &lease, &to).await;
                }
                pushed.map(|()| to)
            }
            Some(RefAction::MoveLocal { lease, to }) => {
                match check_inbound(gate.as_ref(), ctx, bare_repo, &ref_name, local_sha, &to).await {
                    Ok(()) => {
                        moved_tags.insert(ref_name.clone());
                        pulls.push(PulledRef {
                            ref_name,
                            sha: to,
                            expected: Some(lease),
                        });
                        continue;
                    }
                    Err(e) => Err(e),
                }
            }
            // Both get `RefSyncStatus::Diverged`: the two sides disagree
            // and this sweep refuses to force either one. Giving a deletion
            // its own stored variant would mean migrating an enum for no
            // behavioural difference — the *report* is where they part
            // ways, since only one of them is a failure.
            // Forcing one side is `crate::force`'s: a user's (#296), or the
            // mirror's conflict level (#298) through the same path, never
            // under `SyncTrigger::PreServe`.
            Some(RefAction::Diverged(reason)) => {
                if trigger.may_change_history_or_delete()
                    && let (Some(local), Some(remote)) = (local_sha, remote_sha)
                    && let Some(candidate) = crate::conflict::candidate(
                        &resolved.uid,
                        bare_repo,
                        mirror,
                        &ref_name,
                        (local, remote),
                        last_synced,
                        reason,
                    )
                    .await
                {
                    to_resolve.push(candidate);
                    continue;
                }
                changes.status(&ref_name, RefSyncStatus::Diverged, reason);
                report.diverged.push(ref_name.clone());
                continue;
            }
            Some(RefAction::DeletedOneSide) => {
                // A pre-serve run doesn't plan deletions, so it keeps the
                // reason the last run that did plan them wrote.
                let reason = match (mirror.deletions, trigger.may_change_history_or_delete()) {
                    (access::RefDeletionMode::Off, _) => None,
                    (_, true) => deletion_reasons.get(&ref_name).copied(),
                    (_, false) => mirror.ref_status_reasons.get(&ref_name).copied(),
                };
                changes.status(&ref_name, RefSyncStatus::Diverged, reason);
                report.deleted.push(ref_name.clone());
                continue;
            }
        };

        record_outcome(&mut changes, &ref_name, outcome, &mut report);
    }
    changes.pulling(&pulls);
    let pulled = apply_pulls(
        ctx,
        resolved,
        mirror,
        bare_repo,
        &pulls,
        default_branch.as_deref(),
        &moved_tags,
    )
    .await;
    for (ref_name, outcome) in pulled {
        report.pulled += usize::from(outcome.is_ok());
        record_outcome(&mut changes, &ref_name, outcome, &mut report);
    }
    // Before the conflicts: a force records its own ref.
    write_ref_state(ctx, resolved, mirror, &changes, &mut report).await;
    changes.settled();
    // The quarantine sits inside the served mirror: removed while its lock
    // is still held.
    drop(prefetch);
    drop(local_mirror);
    if !to_resolve.is_empty() {
        resolve_conflicts(ctx, resolved, mirror, to_resolve, &mut report).await;
    }
    // Not under `PreServe`, which has a latency bound.
    if trigger.may_change_history_or_delete() {
        purge_expired(ctx, resolved, mirror).await;
    }
    Ok(report)
}

/// The remote's default branch when this run is the one to choose the repo's
/// `HEAD`, which later ones leave alone. `None` otherwise, without asking, and
/// when the remote names no branch this mirror takes: the first branch pulled
/// is the default then.
///
/// # Errors
///
/// The manifest can't be read, or the remote doesn't answer: a `HEAD` chosen
/// without it would stay wrong, while the next run can ask again.
async fn default_branch_to_pull(
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    remote_refs: &std::collections::HashMap<String, String>,
) -> Result<Option<String>> {
    let pulls_a_branch = mirror.direction.allows_pull()
        && remote_refs
            .keys()
            .any(|name| name.starts_with("refs/heads/") && crate::deletion::in_scope(mirror, name));
    if !pulls_a_branch || !crate::pulled_refs::lacks_head(&resolved.remote.get_manifest().await?.0) {
        return Ok(None);
    }
    let default_branch = crate::git_remote::remote_default_branch(&mirror.remote_url, mirror.token.expose()).await?;
    Ok(default_branch.filter(|name| remote_refs.contains_key(name) && crate::deletion::in_scope(mirror, name)))
}

/// Purges what `mirror` keeps for a while so that a user can bring it back,
/// once its time is over: records of deletions, whatever the mode is now, of
/// forced overwrites, and the release trash. Each is only logged if it fails.
///
/// Never on a backup's replica, which outlives what its source deletes, nor
/// when its mark can't be read: the next run can still purge.
async fn purge_expired(ctx: &AppContext, resolved: &ResolvedRepo, mirror: &access::ExternalMirror) {
    match replica_mark::is_replica(ctx.backend().as_ref()).await {
        Ok(false) => {}
        Ok(true) => return,
        Err(e) => {
            warn!(repo = %resolved.uid, mirror = %mirror.id, error = %format!("{e:#}"), "couldn't tell whether this is a replica, nothing expired is purged");
            return;
        }
    }
    if let Err(e) = crate::deletion::purge_expired_applied(ctx, &resolved.uid, mirror).await {
        warn!(repo = %resolved.uid, mirror = %mirror.id, error = %format!("{e:#}"), "couldn't purge expired deletion records");
    }
    if let Err(e) = crate::force::purge_expired(ctx, &resolved.uid, mirror).await {
        warn!(repo = %resolved.uid, mirror = %mirror.id, error = %format!("{e:#}"), "couldn't purge expired forced-overwrite records");
    }
    if let Err(e) = crate::deletion::purge_expired_releases(ctx, resolved, &mirror.id).await {
        warn!(repo = %resolved.uid, mirror = %mirror.id, error = %format!("{e:#}"), "couldn't purge the expired release trash");
    }
}

/// Whether this run would delete if [`access::ExternalMirror::deletions_ready`]
/// didn't hold it back.
fn is_first_deleting_run(mirror: &access::ExternalMirror, trigger: SyncTrigger) -> bool {
    trigger.may_change_history_or_delete()
        && mirror.deletions != access::RefDeletionMode::Off
        && !mirror.deletions_ready
}

/// Drops what `mirror` last synced of every ref this repo doesn't have, and
/// returns the mirror without it. Whether such a ref was deleted here or was
/// pulled and never stored can't be told apart any more, and only the first
/// may be deleted on the forge: a mirror that pulls brings them all back, and
/// one that only pushes leaves them there. Holding the deletions back for one
/// run without this would only have the next one make them.
///
/// Whatever the patterns: widening them later would bring the entry back.
///
/// A ref in `refused` is here although `local_refs`, read from the served
/// mirror, may lack it: its entry stays, or deleting it here later would have
/// the forge bring it back.
///
/// # Errors
///
/// The mirror's record can't be written.
async fn forget_refs_missing_here(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    local_refs: &std::collections::HashMap<String, String>,
    refused: &[gitquarry_core::git::RefusedRef],
) -> Result<access::ExternalMirror> {
    let mut kept = mirror.clone();
    let mut changes = RefChanges::default();
    kept.last_synced.retain(|name, _| {
        let here = local_refs.contains_key(name) || refused.iter().any(|r| r.name == *name);
        if !here {
            changes.forget(name);
        }
        here
    });
    let forgotten = mirror.last_synced.len() - kept.last_synced.len();
    warn!(repo = %resolved.uid, mirror = %mirror.id, forgotten, "first sync that may delete: nothing is deleted, refs missing here are taken as never synced");
    // On its own and first: the refs' outcomes, written at the end, are at
    // most one change per ref and don't all touch what was last synced.
    changes.write(ctx, &resolved.uid, &mirror.id).await?;
    Ok(kept)
}

/// Ends the state [`is_first_deleting_run`] is about, after a run whose ref
/// sync got to the end. Logged, not returned: without it the next run holds
/// its deletions back too.
async fn allow_deletions_from_now_on(
    ctx: &AppContext,
    uid: &Uid,
    mirror: &access::ExternalMirror,
    trigger: SyncTrigger,
) {
    if !is_first_deleting_run(mirror, trigger) {
        return;
    }
    let ready = access::update_mirror(
        ctx.backend().as_ref(),
        &ctx.cipher,
        uid,
        &mirror.id,
        "deletions_ready",
        |mirror| mirror.deletions_ready = true,
    )
    .await;
    if let Err(e) = ready {
        warn!(repo = %uid, mirror = %mirror.id, error = %format!("{e:#}"), "couldn't record the mirror's first deleting run");
    }
}

/// Most refs one run fetches objects for. Whoever can push to the remote can
/// create refs by the thousand; the rest wait for the next run, which finds
/// the ones fetched now already here.
const MAX_FETCH_REFS_PER_SWEEP: usize = 256;

/// Bytes one run's fetch may write. git has no client-side cap on what a
/// fetch takes in (see `git_remote::fetch_untrusted`), and a pull mirror's
/// remote is whoever can push to it. A first pull of a history larger than
/// this never completes; that history comes in by a push instead.
const MAX_SWEEP_FETCH_BYTES: u64 = 2 << 30;

/// Whether [`plan_ref_sync`] reads the remote's objects for this ref: the two
/// sides differ and both exist (ancestry, or a tag's target), or only the
/// remote has it and this mirror pulls it. A ref present on one side only
/// with a `last_synced` sha was deleted, which the planner never acts on
/// here.
fn needs_remote_objects(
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
struct Prefetch {
    /// The scratch dir inside the served mirror and the bare repo in it
    /// that holds the fetched objects.
    fetched: Option<(tempfile::TempDir, std::path::PathBuf)>,
    /// Why nothing was fetched, already without the token.
    error: Option<String>,
    /// Refs past [`MAX_FETCH_REFS_PER_SWEEP`], left for the next run.
    deferred: BTreeSet<String>,
}

impl Prefetch {
    /// Moves the fetched objects into `bare_repo` and returns why some ref's
    /// objects may still be missing, if anything went wrong.
    async fn adopt_into(&self, bare_repo: &Path) -> Option<String> {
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
/// [`sync_mirror_once`] for what it does with a remote sha it lacks.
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
async fn prefetch_remote_objects(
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

/// Applies the conflict levels' candidates and records each ref's outcome:
/// a resolved ref was already recorded `InSync` by the force; the others
/// stay `Diverged`, or `Error` when the force failed.
async fn resolve_conflicts(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    candidates: Vec<crate::conflict::Candidate>,
    report: &mut SyncReport,
) {
    use crate::conflict::Settled;
    let mut changes = RefChanges::default();
    for (candidate, settled) in crate::conflict::resolve(ctx, resolved, mirror, candidates).await {
        let ref_name = candidate.ref_name;
        match settled {
            Settled::Resolved => report.resolved.push(ref_name),
            Settled::Left(reason) => {
                changes.status(&ref_name, RefSyncStatus::Diverged, reason);
                report.diverged.push(ref_name);
            }
            Settled::Capped(reason) => {
                changes.status(&ref_name, RefSyncStatus::Diverged, reason);
                report.resolutions_capped.push(ref_name.clone());
                report.diverged.push(ref_name);
            }
            Settled::Failed(error) => {
                record_error(&mut changes, &ref_name, error, report);
            }
        }
    }
    write_ref_state(ctx, resolved, mirror, &changes, report).await;
}

/// Action of the audit entry for a tag a sync moved to follow the other side.
pub const AUDIT_REF_MOVED: &str = "mirror.ref.move";

/// Audits a tag move the sweep applied on `side` (the side that was moved).
/// Best-effort like every audit write; the detail carries ids, the ref and
/// shas only, never the mirror's URL or token.
async fn audit_ref_move(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    side: &str,
    ref_name: &str,
    old: &str,
    new: &str,
) {
    let repo = match resolved.remote.get_repo_config().await {
        Ok((config, _etag)) if !config.full_name.is_empty() => config.full_name,
        _ => resolved.uid.to_string(),
    };
    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &format!("mirror:{}", mirror.id),
        AUDIT_REF_MOVED,
        &repo,
        Some(format!("{}: {side} {ref_name} {old} -> {new}", mirror.id)),
    )
    .await;
}

/// Refuses a mirror whose two sides can't exchange objects at all, before
/// any fetch or push. git refuses those itself ("the receiving end does not
/// support this repository's hash algorithm", "mismatched algorithms"), but
/// only after a round trip per ref and with a message that names neither
/// side; caught here, every sweep costs the one `ls-remote` a healthy
/// mirror costs too, and `last_error` says what to fix.
///
/// The target's format is read off the ids it advertises. One with no refs
/// shows none, and is taken for SHA-1: no forge in
/// [`access::ExternalMirrorProvider`] creates SHA-256 repositories by
/// default, and a target created as SHA-256 proves it after a first push by
/// hand.
fn check_object_formats(
    local: gitquarry_core::git::ObjectFormat,
    remote_refs: &std::collections::HashMap<String, String>,
    provider: access::ExternalMirrorProvider,
) -> Result<()> {
    use gitquarry_core::git::ObjectFormat;
    let remote = remote_refs.values().find_map(|oid| ObjectFormat::of_oid(oid));
    let provider = match provider {
        access::ExternalMirrorProvider::GitHub => "GitHub",
        access::ExternalMirrorProvider::GitLab => "GitLab",
        access::ExternalMirrorProvider::Codeberg => "Codeberg",
        access::ExternalMirrorProvider::Other => "the target forge",
    };
    match (local, remote) {
        (ObjectFormat::Sha256, None | Some(ObjectFormat::Sha1)) => bail!(
            "this repo uses sha256 object format and {provider} only accepts sha1: \
             nothing is pushed or pulled until the target is a sha256 repository \
             or this repo is rebuilt as sha1 (see docs/object-format.md)"
        ),
        (ObjectFormat::Sha1, Some(ObjectFormat::Sha256)) => bail!(
            "this repo uses sha1 object format and the target repository on {provider} is sha256: \
             nothing is pushed or pulled until both use the same format"
        ),
        (ObjectFormat::Sha1, None | Some(ObjectFormat::Sha1)) | (ObjectFormat::Sha256, Some(ObjectFormat::Sha256)) => {
            Ok(())
        }
    }
}
