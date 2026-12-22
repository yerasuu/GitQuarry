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
use anyhow::{Result, bail};
use futures::stream::{self, TryStreamExt};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::uid::Uid;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, warn};

/// How many CAS-conflict retries [`persist_pulled_ref_to_s3`] attempts
/// before giving up — same bound `storage::merge_requests::next_mr_number`
/// uses for its own CAS retry loop.
pub(crate) const MANIFEST_CAS_MAX_RETRIES: u32 = 8;

/// How often [`run_periodic_sync`] sweeps every repo with at least one
/// enabled mirror — same granularity as `mirror::gc::SWEEP_INTERVAL`; no
/// reason for this to tick any faster than that, and no config knob for it
/// yet (Track A doesn't call for one — see `docs/external-mirror-concept.md`).
const SYNC_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Runs [`sync_all_repos_once`] on [`SYNC_INTERVAL`] until a drain starts —
/// `gitquarry-server` spawns this in-process at startup
/// (`Shutdown::spawn`), same as `mirror::gc::run_periodic_sweep`'s own tick.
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
    /// The periodic [`run_periodic_sync`] tick. Runs to the end, so it may
    /// take every phase the mirror's own configuration enables.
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

/// One sweep: every repo indexed as having an enabled mirror (see
/// `gitquarry_core::storage::settings::list_repos_with_enabled_mirrors`'s
/// "hint, not a fact" doctrine). A repo failing (its mirrors collection
/// itself unreadable, say) only logs and doesn't affect the others —
/// [`sync_repo_mirrors`] already applies the same per-mirror tolerance one
/// level down, so this is the outermost layer of the same discipline, not a
/// new one.
async fn sync_all_repos_once(ctx: &AppContext) -> Result<()> {
    let uids = gitquarry_core::storage::settings::list_repos_with_enabled_mirrors(ctx.backend().as_ref()).await?;
    stream::iter(uids.into_iter().map(Ok::<_, anyhow::Error>))
        .try_for_each_concurrent(Some(REPO_SYNC_CONCURRENCY), |uid| async move {
            let resolved = ResolvedRepo {
                remote: ctx.remote_for_uid(&uid),
                uid: uid.clone(),
            };
            if let Err(e) = sync_repo_mirrors(ctx, &resolved, SyncTrigger::Sweep).await {
                warn!("sync failed for repo {uid}: {e:#}");
            }
            // Here and not in `sync_repo_mirrors`, which the pre-serve hook
            // also calls: a publish changes nothing a clone is served, and a
            // run cut short by that hook's few-second timeout would leave no
            // record of what it did.
            if let Err(e) = crate::publish::run::publish_repo_mirrors(ctx, &resolved).await {
                warn!(repo = %uid, error = %format!("{e:#}"), "publish sweep failed");
            }
            Ok(())
        })
        .await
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
/// tells the two apart; see [`SyncTrigger`] for what each may do.
pub async fn sync_repo_mirrors(ctx: &AppContext, resolved: &ResolvedRepo, trigger: SyncTrigger) -> Result<()> {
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
    sort_by_sync_priority(&mut mirrors);
    for mirror in mirrors.into_iter().filter(|m| m.enabled) {
        let (mut failure, deletions_spent) = match sync_mirror_once(ctx, resolved, &mirror, trigger).await {
            // A per-ref failure never makes this an `Err` — see
            // [`SyncReport`] — so the report is where "the sweep ran but
            // nothing moved" has to be read off.
            Ok(report) => (report.failure_summary(), report.deletions_spent()),
            Err(e) => {
                let error = redacted(&e, &mirror);
                warn!("mirror '{}' ({}) sync failed: {error}", mirror.label, mirror.id);
                (Some(error), u32::MAX)
            }
        };
        // Track B, opt-in: MR discovery assumes Track A's own ref sync
        // right above already pulled every MR's head/base branch locally,
        // so this always runs after, never in parallel with it.
        // Not gated on `trigger`: it creates, edits, closes and marks merged
        // MR records but never moves or deletes a git ref, so it is not one
        // of the phases `SyncTrigger::PreServe` excludes.
        if mirror.sync_merge_requests
            && let Err(e) = crate::mr_sync::sync_merge_requests_once(ctx, resolved, &mirror).await
        {
            let error = redacted(&e, &mirror);
            warn!("MR sync for mirror '{}' ({}) failed: {error}", mirror.label, mirror.id);
            // Only if the ref sync above didn't already fail: that one is
            // the more fundamental failure, and it's usually the cause of
            // this one rather than a second, separate problem.
            failure.get_or_insert(error);
        }
        if mirror.sync_releases && trigger.may_change_history_or_delete() {
            match crate::releases::sync_releases_once(ctx, resolved, &mirror, trigger, deletions_spent).await {
                Ok(report) => {
                    if let Some(error) = report.failure_summary() {
                        failure.get_or_insert(error);
                    }
                }
                Err(e) => {
                    let error = redacted(&e, &mirror);
                    warn!(
                        "release sync for mirror '{}' ({}) failed: {error}",
                        mirror.label, mirror.id
                    );
                    failure.get_or_insert(error);
                }
            }
        }
        record_sync_outcome(ctx, &resolved.uid, &mirror.id, failure).await;
    }
    Ok(())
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
async fn record_sync_outcome(ctx: &AppContext, uid: &Uid, mirror_id: &str, failure: Option<String>) {
    if let Err(e) = access::set_mirror_error(ctx.backend().as_ref(), &ctx.cipher, uid, mirror_id, failure).await {
        warn!("couldn't record sync status for mirror {mirror_id}: {e:#}");
    }
}

/// `e`'s whole chain with `mirror`'s credential taken out, for a log line or
/// an error handed back to a user. git's own errors already come without a
/// credentialed URL, but the far side's text inside them (a `remote:` line,
/// an API error body) is whatever the forge chose to send.
fn redacted(e: &anyhow::Error, mirror: &access::ExternalMirror) -> String {
    crate::git_remote::redact_secrets(&format!("{e:#}"), &[mirror.token.expose()])
}

/// The interactive "sync now" button's real work — unlike
/// [`sync_repo_mirrors`]'s tick (which must never abort just because one
/// mirror failed, and only logs to stderr where a web click can never see
/// it), this syncs exactly the one mirror a user clicked and surfaces
/// whatever `Err` it hits straight back to them instead of swallowing it.
pub async fn sync_one_mirror_now(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
) -> Result<()> {
    // Same exclusion the periodic/pre-serve sweep takes (see
    // [`sweep_lock_key`]): a click landing while one of those runs must
    // queue behind it, not sync the same mirror alongside it.
    let _sweep_guard = ctx.locks.lock(&sweep_lock_key(&resolved.uid)).await;
    let outcome = async {
        // A ref that failed to push is exactly what this click needs to
        // hear about, and `sync_mirror_once` deliberately doesn't `Err` on
        // one (see [`SyncReport`]) — so the report is turned into one here.
        // Without this, a mirror whose every push was rejected still came
        // back as a plain success.
        let report = sync_mirror_once(ctx, resolved, mirror, SyncTrigger::Manual).await?;
        if let Some(failure) = report.failure_summary() {
            bail!("{failure}");
        }
        if mirror.sync_merge_requests {
            crate::mr_sync::sync_merge_requests_once(ctx, resolved, mirror).await?;
        }
        if mirror.sync_releases {
            let report = crate::releases::sync_releases_once(
                ctx,
                resolved,
                mirror,
                SyncTrigger::Manual,
                report.deletions_spent(),
            )
            .await?;
            if let Some(failure) = report.failure_summary() {
                bail!("{failure}");
            }
        }
        Ok(())
    }
    .await
    .map_err(|e| anyhow::anyhow!(redacted(&e, mirror)));
    // Recorded here too, not just on the periodic/push-triggered path: this
    // click and that sweep write the same `last_error`, so a manual sync
    // that succeeds has to clear what the last automatic one left behind.
    record_sync_outcome(
        ctx,
        &resolved.uid,
        &mirror.id,
        outcome.as_ref().err().map(ToString::to_string),
    )
    .await;
    outcome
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
    /// `(ref name, error)`, in sweep order. Already redacted: every git
    /// call that takes a credentialed URL redacts its own `Err`.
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
    /// Diverged refs the mirror's conflict level settled this run (#298),
    /// each with a restorable `force::ForcedOverwrite` record.
    pub resolved: Vec<String>,
    /// Diverged refs a conflict level would have settled, held back because
    /// the mirror reached `force::MAX_FORCES_PER_WINDOW`. Also in
    /// `diverged`; a failure, so `last_error` names them.
    pub resolutions_capped: Vec<String>,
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
    /// deletions a circuit breaker held back and conflict resolutions the
    /// force cap held back, after any ref that failed; deletions waiting for
    /// approval don't.
    pub fn failure_summary(&self) -> Option<String> {
        if let Some((ref_name, error)) = self.errors.first() {
            let more = match self.errors.len() {
                1 => String::new(),
                n => format!(" (and {} more ref(s) failed)", n - 1),
            };
            return Some(format!("{ref_name}: {error}{more}"));
        }
        if let Some(blocked) = &self.deletions_blocked {
            return Some(blocked.clone());
        }
        if !self.resolutions_capped.is_empty() {
            return Some(format!(
                "automatic conflict resolution held back: this mirror already forced {} refs in the last 24 hours; still diverged: {}",
                crate::force::MAX_FORCES_PER_WINDOW,
                self.resolutions_capped.join(", ")
            ));
        }
        if self.diverged.is_empty() {
            return None;
        }
        Some(format!(
            "diverged, not synced (neither side is an ancestor of the other, or a tag points elsewhere): {}",
            self.diverged.join(", ")
        ))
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

/// Makes a pulled ref real, not just a local cache hit: `RefAction::Pull`'s
/// `gitquarry_core::git::update_ref` only touches `bare_repo` on disk, but
/// S3 (the actual source of truth every other reader — ssh/http serving,
/// the web UI, and critically `AppContext::open_mirror`'s own
/// `sync_bare_repo_from_s3`) has no idea a pull ever happened until this
/// also runs. Without it, the very next `open_mirror` call *anywhere*
/// (including this same mirror's next sync tick) resyncs `bare_repo` from
/// the still-stale manifest and quietly throws the pulled ref away — from
/// every other caller's perspective, the pull never happened. Same
/// pack-then-CAS-manifest shape `mirror::hook::run_pre_receive_hook` uses
/// for a real push, with the same CAS-conflict retry loop for a concurrent
/// write (a real push landing on this ref at the same moment) racing this
/// one.
///
/// With a `lease`, the manifest must still hold exactly that sha for
/// `ref_name` on every attempt, or nothing is written: what replaces an
/// existing ref is decided against the sha the planner saw, never whatever
/// landed since.
pub(crate) async fn persist_pulled_ref_to_s3(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    bare_repo: &Path,
    ref_name: &str,
    sha: &str,
    lease: Option<&str>,
) -> Result<()> {
    for attempt in 1..=MANIFEST_CAS_MAX_RETRIES {
        let (manifest, etag) = resolved.remote.get_manifest().await?;
        let old_sha = manifest.refs.get(ref_name).cloned();
        if let Some(lease) = lease
            && old_sha.as_deref() != Some(lease)
        {
            bail!("'{ref_name}' changed in this repo since the sync read it at {lease}; not moved");
        }
        let have_tips: Vec<String> = manifest.refs.values().cloned().collect();
        let scratch = gitquarry_core::git::scratch_dir(bare_repo)?;
        let mut uploaded_bytes = 0;
        if let Some(pack) =
            gitquarry_core::git::pack_objects_for_push(bare_repo, sha, &have_tips, scratch.path()).await?
        {
            // Best-effort size read, same tolerance the pre-receive hook's
            // own accounting has.
            if let Ok(meta) = tokio::fs::metadata(&pack.pack_path).await {
                uploaded_bytes = meta.len();
            }
            resolved
                .remote
                .upload_pack(&pack.base_name, &pack.pack_path, &pack.idx_path)
                .await?;
        }
        let mut new_manifest = manifest;
        new_manifest.refs.insert(ref_name.to_string(), sha.to_string());
        if new_manifest.head.is_none() {
            new_manifest.head = Some(ref_name.to_string());
        }
        match resolved.remote.put_manifest(&new_manifest, etag.as_deref()).await? {
            Cas::Ok => {
                // Counted exactly like a push's own packs
                // (`mirror::hook::run_pre_receive_hook`): without this the
                // owner's quota never grows from mirrored data, so the
                // quota check `mirror::policy` applies to a pull could
                // never trip no matter how much arrives that way.
                if uploaded_bytes > 0 {
                    gitquarry_core::storage::settings::bump_pack_bytes(
                        ctx.backend().as_ref(),
                        &ctx.cipher,
                        &resolved.uid,
                        uploaded_bytes,
                    )
                    .await;
                }
                // Same scoping as the pre-receive hook's own call: any
                // branch counts, a tag doesn't (it surfaces as a release).
                if let Some(branch) = ref_name.strip_prefix("refs/heads/") {
                    let range = match &old_sha {
                        Some(old) => format!("{old}..{sha}"),
                        None => sha.to_string(),
                    };
                    let commits = gitquarry_core::git::rev_list_count(bare_repo, &range)
                        .await
                        .unwrap_or(0);
                    gitquarry_core::storage::settings::touch_last_push(
                        ctx.backend().as_ref(),
                        &ctx.cipher,
                        &resolved.uid,
                        commits.try_into().unwrap_or(u32::MAX),
                        branch,
                    )
                    .await;
                }
                return Ok(());
            }
            Cas::Conflict if attempt < MANIFEST_CAS_MAX_RETRIES => {
                gitquarry_core::storage::cas_retry_backoff(attempt).await;
                continue;
            }
            Cas::Conflict => break,
        }
    }
    bail!(
        "too many CAS conflicts persisting pulled ref '{ref_name}' to S3 (giving up after {MANIFEST_CAS_MAX_RETRIES} attempts)"
    )
}

/// Best-effort per-ref status write, with the reason that explains it (or
/// none). Deliberately not `?` at the call sites: this sweep's contract is
/// that one ref's trouble never stops the rest, and a bucket write failing
/// while *recording* trouble is the worst possible reason to abandon every
/// remaining ref.
async fn record_ref_status(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    ref_name: &str,
    status: RefSyncStatus,
    reason: Option<RefStatusReason>,
) {
    if let Err(e) = access::set_ref_status_with_reason(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &resolved.uid,
        &mirror.id,
        ref_name,
        status,
        reason,
    )
    .await
    {
        warn!("couldn't record status for '{ref_name}' on mirror {}: {e:#}", mirror.id);
    }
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
/// Under [`SyncTrigger::Sweep`] and [`SyncTrigger::Manual`] a diverged branch
/// or tag whose class level isn't `Manual` is forced after the ref loop,
/// through `crate::force`'s checks, record, lease and audit (see
/// `crate::conflict`), with the repo's own lock released first. The caller
/// holds the repo's sweep lock, as [`sync_repo_mirrors`] and
/// [`sync_one_mirror_now`] do.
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
    let remote_refs = crate::git_remote::ls_remote_refs(&url, &token).await?;
    let prefetch = prefetch_remote_objects(ctx, resolved, mirror, &remote_refs).await?;

    let local_mirror = ctx.open_mirror(resolved).await?;
    let bare_repo = &local_mirror.path;
    let fetch_error = prefetch.adopt_into(bare_repo).await;
    let local_refs = crate::git_remote::list_refs_with_sha(bare_repo).await?;
    let missing = crate::git_remote::missing_objects(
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
    let mut deletion_reasons = BTreeMap::new();
    let mut settled = BTreeSet::new();
    if trigger.may_change_history_or_delete() && mirror.deletions != access::RefDeletionMode::Off {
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
                    record_ref_status(
                        ctx,
                        resolved,
                        mirror,
                        &ref_name,
                        RefSyncStatus::Error(error.clone()),
                        None,
                    )
                    .await;
                    settled.insert(ref_name.clone());
                    report.errors.push((ref_name, error));
                }
                settled.extend(run.applied.iter().cloned());
                report.deletions_applied = run.applied;
                report.deletions_pending = run.pending;
                report.deletions_blocked = run.blocked;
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
    for ref_name in ref_names {
        if settled.contains(&ref_name) {
            continue;
        }
        let local_sha = local_refs.get(&ref_name).map(String::as_str);
        let remote_sha = remote_refs.get(&ref_name).map(String::as_str);
        let last_synced = mirror.last_synced.get(&ref_name).map(String::as_str);

        if local_sha.is_none() && remote_sha.is_none() {
            if let Err(e) = access::forget_ref(
                ctx.backend().as_ref(),
                &ctx.cipher,
                &resolved.uid,
                &mirror.id,
                &ref_name,
            )
            .await
            {
                warn!(
                    "couldn't forget '{ref_name}' gone from both sides of mirror {}: {e:#}",
                    mirror.id
                );
            }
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
                record_ref_status(ctx, resolved, mirror, &ref_name, RefSyncStatus::Diverged, reason).await;
                report.diverged.push(ref_name.clone());
                continue;
            }
            if prefetch.deferred.contains(&ref_name) {
                // No status write: the refs past the cap are the ones a
                // remote with thousands of new refs makes plentiful, and each
                // write is a bucket round trip. The next run fetches them.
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
            record_ref_status(
                ctx,
                resolved,
                mirror,
                &ref_name,
                RefSyncStatus::Error(error.clone()),
                None,
            )
            .await;
            report.errors.push((ref_name.clone(), error));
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
                record_ref_status(
                    ctx,
                    resolved,
                    mirror,
                    &ref_name,
                    RefSyncStatus::Error(e.to_string()),
                    None,
                )
                .await;
                report.errors.push((ref_name.clone(), e.to_string()));
                continue;
            }
        };

        let outcome = match action {
            None => continue,
            Some(RefAction::Record(sha)) => Ok(sha),
            Some(RefAction::Push(sha)) => {
                crate::git_remote::push_to_remote_url(bare_repo, &url, &token, &[format!("{ref_name}:{ref_name}")])
                    .await
                    .inspect(|()| report.pushed += 1)
                    .map(|()| sha)
            }
            Some(RefAction::Pull(sha)) => {
                async {
                    check_inbound(gate.as_ref(), ctx, bare_repo, &ref_name, local_sha, &sha).await?;
                    gitquarry_core::git::update_ref(bare_repo, &ref_name, &sha).await?;
                    persist_pulled_ref_to_s3(ctx, resolved, bare_repo, &ref_name, &sha, None).await?;
                    report.pulled += 1;
                    Ok(sha)
                }
                .await
            }
            Some(RefAction::MoveRemote { lease, to }) => {
                let pushed = crate::git_remote::push_atomic_with_leases(
                    bare_repo,
                    &url,
                    &token,
                    &[(ref_name.clone(), lease.clone())],
                    &[format!("{ref_name}:{ref_name}")],
                )
                .await;
                if pushed.is_ok() {
                    report.pushed += 1;
                    audit_ref_move(ctx, resolved, mirror, "remote", &ref_name, &lease, &to).await;
                }
                pushed.map(|()| to)
            }
            Some(RefAction::MoveLocal { lease, to }) => {
                async {
                    check_inbound(gate.as_ref(), ctx, bare_repo, &ref_name, local_sha, &to).await?;
                    // The manifest before the bare repo, unlike a pull: a
                    // lost lease must leave nothing moved anywhere.
                    persist_pulled_ref_to_s3(ctx, resolved, bare_repo, &ref_name, &to, Some(&lease)).await?;
                    gitquarry_core::git::update_ref(bare_repo, &ref_name, &to).await?;
                    report.pulled += 1;
                    audit_ref_move(ctx, resolved, mirror, "local", &ref_name, &lease, &to).await;
                    Ok(to)
                }
                .await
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
                    && let Some(candidate) =
                        crate::conflict::candidate(bare_repo, mirror, &ref_name, (local, remote), last_synced, reason)
                            .await
                {
                    to_resolve.push(candidate);
                    continue;
                }
                record_ref_status(ctx, resolved, mirror, &ref_name, RefSyncStatus::Diverged, reason).await;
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
                record_ref_status(ctx, resolved, mirror, &ref_name, RefSyncStatus::Diverged, reason).await;
                report.deleted.push(ref_name.clone());
                continue;
            }
        };

        match outcome {
            Ok(sha) => {
                // Logged, not propagated: the ref itself did sync. Losing
                // the bookkeeping only costs a redundant `Record` next
                // tick, which is no reason to drop the refs still queued.
                if let Err(e) = access::update_last_synced(
                    ctx.backend().as_ref(),
                    &ctx.cipher,
                    &resolved.uid,
                    &mirror.id,
                    &ref_name,
                    &sha,
                )
                .await
                {
                    warn!(
                        "'{ref_name}' synced but recording it on mirror {} failed: {e:#}",
                        mirror.id
                    );
                }
            }
            Err(e) => {
                record_ref_status(
                    ctx,
                    resolved,
                    mirror,
                    &ref_name,
                    RefSyncStatus::Error(e.to_string()),
                    None,
                )
                .await;
                report.errors.push((ref_name.clone(), e.to_string()));
            }
        }
    }
    // The quarantine sits inside the served mirror: removed while its lock
    // is still held.
    drop(prefetch);
    drop(local_mirror);
    if !to_resolve.is_empty() {
        resolve_conflicts(ctx, resolved, mirror, to_resolve, &mut report).await;
    }
    // Whatever the mode: records of deletions applied while it was another
    // one still expire. Not under `PreServe`, which has a latency bound.
    if trigger.may_change_history_or_delete()
        && let Err(e) = crate::deletion::purge_expired_applied(ctx, &resolved.uid, mirror).await
    {
        warn!(repo = %resolved.uid, mirror = %mirror.id, error = %format!("{e:#}"), "couldn't purge expired deletion records");
    }
    if trigger.may_change_history_or_delete()
        && let Err(e) = crate::force::purge_expired(ctx, &resolved.uid, mirror).await
    {
        warn!(repo = %resolved.uid, mirror = %mirror.id, error = %format!("{e:#}"), "couldn't purge expired forced-overwrite records");
    }
    if trigger.may_change_history_or_delete()
        && let Err(e) = crate::deletion::purge_expired_releases(ctx, resolved, &mirror.id).await
    {
        warn!(repo = %resolved.uid, mirror = %mirror.id, error = %format!("{e:#}"), "couldn't purge the expired release trash");
    }
    Ok(report)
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
            crate::deletion::in_scope(mirror, name)
                && crate::validate::validate_mirror_ref_name(name).is_ok()
                && needs_remote_objects(
                    local_refs.get(*name).map(String::as_str),
                    Some(sha),
                    mirror.last_synced.get(*name).map(String::as_str),
                    mirror.direction,
                )
        })
        .collect();
    let missing = crate::git_remote::missing_objects(&served.path, wanted.iter().map(|(_, sha)| sha.as_str())).await?;
    wanted.retain(|(_, sha)| missing.contains(*sha));
    wanted.sort();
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
    for (candidate, settled) in crate::conflict::resolve(ctx, resolved, mirror, candidates).await {
        let ref_name = candidate.ref_name;
        match settled {
            Settled::Resolved => report.resolved.push(ref_name),
            Settled::Left(reason) => {
                record_ref_status(ctx, resolved, mirror, &ref_name, RefSyncStatus::Diverged, reason).await;
                report.diverged.push(ref_name);
            }
            Settled::Capped(reason) => {
                record_ref_status(ctx, resolved, mirror, &ref_name, RefSyncStatus::Diverged, reason).await;
                report.resolutions_capped.push(ref_name.clone());
                report.diverged.push(ref_name);
            }
            Settled::Failed(error) => {
                record_ref_status(
                    ctx,
                    resolved,
                    mirror,
                    &ref_name,
                    RefSyncStatus::Error(error.clone()),
                    None,
                )
                .await;
                report.errors.push((ref_name, error));
            }
        }
    }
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
