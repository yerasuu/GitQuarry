//! The bucket lease on one repo's mirror work, which keeps two servers on the
//! same bucket (a blue-green overlap, #316) from syncing or publishing the
//! same repo's mirrors at once. `engine::sweep_lock_key` is the same
//! exclusion within one process and is always taken first, so whoever waits
//! on it finds the lease already given back.
//!
//! One lease per repo, not per mirror, like that lock: a mirror's sync can
//! correct what the repo's other mirrors last synced, and the merge request
//! sync writes records of the repo itself.

use anyhow::{Result, bail};
use gitquarry_core::app::AppContext;
use gitquarry_core::lease::{self, Lease};
use gitquarry_core::storage::uid::Uid;
use std::time::Duration;

/// How long somebody's click waits for a sweep of another instance to end
/// before it is told to try again. A sweep is cut soon after its instance
/// starts to drain, which is when two instances overlap.
const USER_WAIT: Duration = Duration::from_secs(20);

const USER_RETRY: Duration = Duration::from_secs(1);

fn name(uid: &Uid) -> String {
    format!("{}/{uid}", lease::MIRROR_SYNC)
}

/// For a sweep nobody asked for: `None` while another instance is at this
/// repo's mirrors, and its sweep is then the one that counts.
///
/// # Errors
///
/// The lease couldn't be read or written; the repo must not be synced then.
pub(crate) async fn try_take(ctx: &AppContext, uid: &Uid) -> Result<Option<Lease>> {
    // `ctx.backend`, not `ctx.backend()`: within a web request the latter
    // answers a repeated read from memory, and a lease is read to learn what
    // another process just wrote.
    Lease::try_acquire(&ctx.backend, &ctx.cipher, &name(uid), lease::TTL).await
}

/// For a user's action, which queues behind a sweep in this process and so
/// waits a little for one in another.
///
/// # Errors
///
/// Another instance kept the lease for all of [`USER_WAIT`], or the lease
/// couldn't be read or written.
pub(crate) async fn take(ctx: &AppContext, uid: &Uid) -> Result<Lease> {
    let give_up = tokio::time::Instant::now() + USER_WAIT;
    loop {
        if let Some(lease) = try_take(ctx, uid).await? {
            return Ok(lease);
        }
        if tokio::time::Instant::now() >= give_up {
            bail!("another instance of this server is syncing this repository's mirrors right now; try again shortly");
        }
        tokio::time::sleep(USER_RETRY).await;
    }
}

/// What a user's action answers when its lease expired under it.
pub(crate) const LOST: &str =
    "stopped: this server lost its turn on this repository's mirrors to another instance; try again";
