//! Syncing one repo's mirrors, in order, and recording how each went.

use super::deletions::allow_deletions_from_now_on;
use super::mirror::sync_mirror_once;
use super::report::SyncReport;
use super::sweep::sweep_lock_key;
use super::{SyncTrigger, redacted};
use crate::access::{self};
use crate::archived::{MirrorWrites, WritesRefused};
use crate::notice::SyncNotice;
use crate::rate_limit::limited_until;
use crate::sweep_lease;
use anyhow::{Result, bail};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::backup::replica_mark;
use gitquarry_core::storage::uid::Uid;
use gitquarry_wire::without_contents;
use tracing::{debug, warn};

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
    //
    // This first look only saves the rest its reads: another process may have
    // just deleted the repo, so it is asked again once there is work to do.
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    if config.deleted_at.is_some() {
        return Ok(());
    }
    let mut mirrors = crate::domain::list(ctx, &resolved.uid).await?;
    // Every repo served comes through here and most have no mirror: those
    // must not pay for a lease, nor for a look at the replica mark, which no
    // cache answers.
    if !mirrors.iter().any(|mirror| mirror.enabled) {
        return Ok(());
    }
    if replica_mark::is_replica(ctx.backend().as_ref()).await? {
        debug!(repo = %resolved.uid, ?trigger, "mirrors not synced: this bucket is a backup's replica");
        return Ok(());
    }
    let Some(lease) = sweep_lease::try_take(ctx, &resolved.uid).await? else {
        debug!(repo = %resolved.uid, ?trigger, "mirrors not synced: another instance on this bucket is syncing them");
        return Ok(());
    };
    if resolved.remote.get_repo_config_uncached().await?.deleted_at.is_some() {
        return Ok(());
    }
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
        let mirror = match stored_now(ctx, &resolved.uid, &listed.id).await {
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

/// The mirror as stored now, past the read cache: another process may have just
/// disabled it, or turned off its deletions, and what another server's sync
/// left in it says which refs were deleted.
async fn stored_now(ctx: &AppContext, uid: &Uid, mirror_id: &str) -> Result<Option<(access::ExternalMirror, String)>> {
    let (mirror, etag) =
        access::get_external_mirror(ctx.latest_backend().as_ref(), &ctx.cipher, uid, mirror_id).await?;
    Ok(mirror.zip(etag))
}

/// Runs every phase of one mirror and records how it went on the mirror.
/// Returns what failed first, without the token. The caller holds the repo's
/// sweep lock and its lease.
///
/// One phase's failure doesn't hold back the next: a branch that stays
/// diverged would otherwise keep a release from ever syncing. The forge's rate
/// limit in the MR phase does hold back the releases, whatever `trigger`: both
/// ask the same API with the same token. An archived or
/// deleted repo holds back every phase ([`crate::archived`]), and one that
/// becomes so meanwhile whatever is left, as does a change to the mirror.
async fn sync_phases(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &access::ExternalMirror,
    trigger: SyncTrigger,
) -> Option<String> {
    let writes = MirrorWrites { ctx, resolved, mirror };
    let refs = sync_mirror_once(ctx, resolved, mirror, trigger).await;
    let waits = refs.as_ref().is_ok_and(SyncReport::waits);
    let refs_synced = refs.is_ok() && !waits;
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
    let syncs_releases = mirror.sync_releases && trigger.may_change_history_or_delete();
    // Asked again: what comes next also writes merge requests and releases
    // here, which an archived or deleted repo takes no more than its remote does.
    let mut runs = !waits;
    if runs
        && (mirror.sync_merge_requests || syncs_releases)
        && let Err(refused) = writes.allowed().await
    {
        runs = false;
        failure.get_or_insert(refused.outcome());
    }
    if runs
        && mirror.sync_merge_requests
        && let Err(e) = crate::mr_sync::sync_merge_requests_once(ctx, resolved, mirror, trigger).await
    {
        // Only if the ref sync above didn't already fail: that one is
        // the more fundamental failure, and it's usually the cause of
        // this one rather than a second, separate problem.
        if let Some(refused) = WritesRefused::of(&e) {
            runs = false;
            failure.get_or_insert(refused.outcome());
        } else {
            let limit = limited_until(&e);
            rate_limited = limit.is_some();
            let error = redacted(&e, mirror);
            warn!(repo = %resolved.uid, mirror = %mirror.id, label = ?mirror.label, %error, "MR sync failed");
            failure.get_or_insert((error, limit.map(SyncNotice::rate_limited)));
        }
    }
    if runs && syncs_releases && !rate_limited {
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
    record_sync_outcome(ctx, &resolved.uid, mirror, failure.as_deref(), notice.as_ref()).await;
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
    mirror: &access::ExternalMirror,
    failure: Option<&str>,
    notice: Option<&SyncNotice>,
) {
    let backend = ctx.backend();
    if let Err(e) = access::set_run_outcome(backend.as_ref(), &ctx.cipher, uid, mirror, failure, notice).await {
        warn!(repo = %uid, mirror = %mirror.id, error = %without_contents(&e), "couldn't record sync status");
    }
}

/// The interactive "sync now" button's real work — unlike
/// [`sync_repo_mirrors`]'s tick (which must never abort just because one
/// mirror failed, and only logs to stderr where a web click can never see
/// it), this syncs exactly the one mirror a user clicked and surfaces
/// whatever `Err` it hits straight back to them instead of swallowing it.
///
/// The mirror synced is the stored one as it is once every sync before this
/// one is done, which may have changed it. `mirror`, as the user saw it, only
/// tells which one, and whether it was disabled while this waited.
///
/// # Errors
///
/// The mirror is gone, or disabled since `mirror` was read, its repo is archived or deleted by the time it is this
/// sync's turn, its sync failed as a whole or for some ref, or another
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
    match lease.run(sync_stored_mirror_now(ctx, resolved, mirror)).await {
        Some(outcome) => outcome,
        None => bail!(sweep_lease::LOST),
    }
}

/// [`sync_one_mirror_now`] once it is this caller's turn: it holds the repo's
/// sweep lock and its lease.
async fn sync_stored_mirror_now(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    seen: &access::ExternalMirror,
) -> Result<()> {
    let Some((mirror, _etag)) = stored_now(ctx, &resolved.uid, &seen.id).await? else {
        bail!("no such external mirror: {}", seen.id);
    };
    if seen.enabled && !mirror.enabled {
        bail!("the mirror was disabled before its turn came: nothing was synced");
    }
    // A ref that failed to push is exactly what this click needs to hear about,
    // and so is anything else that kept a phase from its end.
    match sync_phases(ctx, resolved, &mirror, SyncTrigger::Manual).await {
        Some(failure) => bail!("{failure}"),
        None => Ok(()),
    }
}
