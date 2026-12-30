//! Deletes the tokens that expired long ago. They open nothing and can't be
//! brought back, so all they are kept for is that their owner sees what stopped
//! working, and why.

use super::trail::record_expired;
use super::{delete_confirmed, try_forget_revoked};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::PersonalAccessToken;
use crate::backup::replica_mark;
use crate::lease::{self, Lease};
use anyhow::Result;
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// How long an expired token stays listed.
pub const EXPIRED_KEPT_DAYS: u32 = 90;

const SWEEP_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// Or two instances would each audit the same deletion.
const LEASE: &str = "expired-tokens";

/// Whether `token` expired [`EXPIRED_KEPT_DAYS`] ago or more. Never one whose
/// expiry can't be read: it opens nothing, but nothing says since when.
pub(super) fn is_overdue(token: &PersonalAccessToken) -> bool {
    let expired_at = token
        .expires_at
        .as_deref()
        .and_then(gitquarry_forge_clients::stamp::to_unix)
        .and_then(|at| u64::try_from(at).ok());
    expired_at.is_some_and(|at| at + u64::from(EXPIRED_KEPT_DAYS) * 86400 <= unix_secs())
}

/// Runs [`sweep_expired`] every few hours until a drain starts. Meant to run
/// detached ([`crate::shutdown::Shutdown::spawn_periodic`]): a failure logs and
/// waits for the next tick.
pub async fn run_periodic_sweep(ctx: Arc<AppContext>) {
    let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
    while ctx.shutdown.next_tick(&mut ticker).await {
        match sweep_expired(&ctx).await {
            Ok(0) => {}
            Ok(deleted) => info!(deleted, "deleted tokens that expired long ago"),
            Err(e) => warn!(error = %without_contents(&e), "expired token sweep failed"),
        }
    }
}

/// Deletes every token that expired [`EXPIRED_KEPT_DAYS`] ago or more, whoever
/// owns it, with what is kept about it, and audits each as `pat.expire`. Returns
/// how many. One that can't be deleted is logged and left for the next sweep.
///
/// Does nothing on a bucket marked as a backup's replica ([`replica_mark`]), nor
/// while another instance is at it.
///
/// # Errors
///
/// The tokens or the mark couldn't be read, or the lease couldn't be taken.
pub async fn sweep_expired(ctx: &AppContext) -> Result<usize> {
    let backend = ctx.backend();
    if replica_mark::is_replica(backend.as_ref()).await? {
        return Ok(0);
    }
    let mut overdue = access::read_every_token(backend.as_ref(), &ctx.cipher).await?;
    overdue.retain(is_overdue);
    if overdue.is_empty() {
        return Ok(0);
    }
    let Some(lease) = Lease::try_acquire(&backend, &ctx.cipher, LEASE, lease::TTL).await? else {
        return Ok(0);
    };
    let deleted = lease.run(delete_overdue(ctx, overdue)).await;
    Ok(deleted.unwrap_or_else(|| {
        warn!("expired token sweep cut short: another instance took its lease");
        0
    }))
}

async fn delete_overdue(ctx: &AppContext, overdue: Vec<PersonalAccessToken>) -> usize {
    let mut deleted = 0;
    for listed in overdue {
        // Past the caches and with the lease held: another instance may have
        // deleted it, or renewed it before it expired.
        let latest = ctx.latest_backend();
        let token = match access::get_pat(latest.as_ref(), &ctx.cipher, listed.uid.as_str()).await {
            Ok(Some(token)) if is_overdue(&token) => token,
            Ok(_) => continue,
            Err(e) => {
                warn!(token = %listed.uid, error = %without_contents(&e), "couldn't read an expired token");
                continue;
            }
        };
        if let Err(e) = delete_confirmed(ctx, &token).await {
            warn!(token = %token.uid, error = %without_contents(&e), "couldn't delete an expired token");
            continue;
        }
        record_expired(ctx, &token).await;
        deleted += 1;
    }
    if deleted > 0 {
        try_forget_revoked(ctx).await;
    }
    deleted
}
