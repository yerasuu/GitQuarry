//! External mirror sync — push/pull against a non-gitquarry forge
//! (GitHub/GitLab/Codeberg), see `docs/external-mirror-concept.md`. Moved
//! out of `gitquarry-core::mirror::external` into its own crate
//! (`docs/external-mirror-concept.md`) purely for code
//! organization — `gitquarry-server` calls straight into this module
//! in-process (via `gitquarry_core::mirror::MirrorSyncHook`, since core
//! itself can't depend on this crate), the same process and bare-repo
//! filesystem `gitquarry_core::app::AppContext::open_mirror` already owns
//! the locking for.

mod deletions;
mod mirror;
mod plan;
mod prefetch;
mod repo;
mod report;
mod sweep;

use crate::access::{self};
use gitquarry_core::app::AppContext;
use gitquarry_wire::without_contents;
pub use mirror::{AUDIT_REF_MOVED, sync_mirror_once};
pub use repo::{sort_by_sync_priority, sync_one_mirror_now, sync_repo_mirrors};
pub use report::SyncReport;
use std::sync::Arc;
use std::time::Duration;
pub(crate) use sweep::sweep_lock_key;
use sweep::sync_all_repos_once;
use tracing::warn;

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
    /// `REPO_SYNC_LIMIT`, as a process exit would cut it, so it may take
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

/// `e`'s whole chain with `mirror`'s credential taken out, for a log line or
/// an error handed back to a user. git's own errors already come without a
/// credentialed URL, but the far side's text inside them (a `remote:` line,
/// an API error body) is whatever the forge chose to send.
pub(crate) fn redacted(e: &anyhow::Error, mirror: &access::ExternalMirror) -> String {
    crate::git_remote::redact_secrets(&without_contents(e), &[mirror.token.expose()])
}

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
// Stays in this module: `Shutdown` names the task by the function's path.
pub async fn run_periodic_sync(ctx: Arc<AppContext>) {
    let mut ticker = tokio::time::interval(SYNC_INTERVAL);
    while ctx.shutdown.next_tick(&mut ticker).await {
        if let Err(e) = sync_all_repos_once(&ctx).await {
            warn!("sync tick failed: {}", without_contents(&e));
        }
    }
}
