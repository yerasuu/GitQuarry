//! The periodic sweep over every repo that has an enabled mirror.

use super::SyncTrigger;
use super::repo::sync_repo_mirrors;
use anyhow::Result;
use futures::stream::{self, TryStreamExt};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::backup::replica_mark;
use gitquarry_core::storage::uid::Uid;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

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
/// own key (`AppContext::open_mirror`'s), which [`sync_mirror_once`](super::sync_mirror_once) takes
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
