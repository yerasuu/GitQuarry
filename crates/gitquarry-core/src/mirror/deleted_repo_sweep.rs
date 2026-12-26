//! Purges soft-deleted repos (`domain::repo::delete`) once their grace
//! window (`domain::repo::DELETE_GRACE_SECS`) elapses — the automatic half
//! of "delete has a recovery window": nothing prompts for a second, final
//! confirmation, a repo nobody restored in time just quietly becomes gone.
//!
//! Scans `.conf/index/repo-deleted` rather than every repo in the bucket —
//! same reasoning [`crate::storage::settings::list_visible_repo_uids`]
//! already has for the anonymous repo listing.
//!
//! Never runs on a bucket marked as a backup's replica
//! ([`crate::backup::replica_mark`]).

use crate::app::{AppContext, ResolvedRepo};
use crate::backup::replica_mark;
use crate::domain;
use crate::storage::{self, Cas};
use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

/// Much coarser than [`super::gc::run_periodic_sweep`]'s interval:
/// purging a repo is a rare, deliberate-consequence event, not a cache
/// trim, so there's no reason to check more often than this.
const SWEEP_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// Runs [`sweep_once`] on [`SWEEP_INTERVAL`] until a drain starts. Meant to
/// run detached ([`crate::shutdown::Shutdown::spawn_periodic`]), same as [`super::gc::run_periodic_sweep`] and
/// `gitquarry_mirror_external::engine::run_periodic_sync` — a sweep failure must never take
/// down ssh://, git-smart-HTTP, or the web UI.
pub async fn run_periodic_sweep(ctx: Arc<AppContext>) {
    let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
    while ctx.shutdown.next_tick(&mut ticker).await {
        if let Err(e) = sweep_once(&ctx).await {
            warn!(error = %e, "deleted-repo sweep failed");
        }
    }
}

async fn sweep_once(ctx: &AppContext) -> Result<()> {
    let backend = ctx.backend();
    // A mark that can't be read skips the pass too: the next one is hours
    // away, a purge is for good.
    if replica_mark::is_replica(backend.as_ref()).await? {
        info!(
            mark = replica_mark::KEY,
            "deleted-repo sweep skipped: this bucket is a backup's replica, so deleted repos stay until purged by hand"
        );
        return Ok(());
    }
    for uid in storage::settings::list_deleted_repo_uids(backend.as_ref()).await? {
        // Past the caches: a config from before another process deleted the repo
        // would take it off the index, and nothing would ever purge it.
        let latest = ctx.latest_backend();
        let found = match storage::settings::find_repo_config(latest.as_ref(), uid.as_str(), &ctx.cipher).await {
            Ok(found) => found,
            Err(e) => {
                warn!(%uid, error = %e, "deleted-repo sweep: couldn't read config");
                continue;
            }
        };
        let Some((config, etag, deleted_at)) =
            found.and_then(|(config, etag)| config.deleted_at.map(|deleted_at| (config, etag, deleted_at)))
        else {
            // Index says deleted, config disagrees (restored since, or a
            // stale entry left by a failed index write) or is gone (a purge
            // cut before it reached the index) -- self-heal the
            // index and move on, same tolerance every other index in this
            // codebase already has.
            storage::settings::set_deleted_index(backend.as_ref(), &ctx.cipher, &uid, false).await;
            continue;
        };
        if domain::repo::grace_seconds_remaining(deleted_at) > 0 {
            continue;
        }
        let resolved = ResolvedRepo {
            remote: ctx.remote_for_uid(&uid),
            uid: uid.clone(),
        };
        // At the etag whose grace was just checked: a repo restored and
        // deleted again since has a fresh grace window, and the next tick
        // judges that one.
        match domain::repo::purge_over(ctx, &resolved, &config.full_name, &etag).await {
            Ok(Cas::Ok) => {}
            Ok(Cas::Conflict) => debug!(%uid, "deleted-repo sweep: config changed since its grace was checked"),
            Err(e) => warn!(%uid, error = %e, "deleted-repo sweep: couldn't purge"),
        }
    }
    Ok(())
}
