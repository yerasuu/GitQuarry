//! A forge's rate limit, remembered on the mirror it hit
//! ([`ExternalMirror::rate_limited_until`]). The REST clients last one pass, so
//! without it every tick, and every clone the pre-serve sync runs for, would
//! ask the forge again with the limit still on, which GitHub answers with a
//! longer one.

use crate::access::{self, ExternalMirror};
use crate::engine::SyncTrigger;
use gitquarry_core::app::AppContext;
use gitquarry_core::storage::uid::Uid;
use gitquarry_forge_clients::ForgeError;
use gitquarry_wire::without_contents;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::warn;

/// When the rate limit `e` failed on ends, `None` if it failed on anything
/// else. The adapters add context around the typed error, so this looks
/// through the chain.
pub(crate) fn limited_until(e: &anyhow::Error) -> Option<SystemTime> {
    e.chain().find_map(|cause| match cause.downcast_ref::<ForgeError>() {
        Some(ForgeError::RateLimited { until }) => Some(*until),
        _ => None,
    })
}

/// The end of the limit that keeps this run from asking `mirror`'s forge
/// anything. Never one for [`SyncTrigger::Manual`], which retries at once as
/// it does after any other failure.
pub(crate) fn standing(mirror: &ExternalMirror, trigger: SyncTrigger) -> Option<SystemTime> {
    if matches!(trigger, SyncTrigger::Manual) {
        return None;
    }
    let until = UNIX_EPOCH.checked_add(Duration::from_secs(mirror.rate_limited_until?))?;
    (until > SystemTime::now()).then_some(until)
}

/// Stores the limit a pass that did ask the forge ended on, or with `None`
/// forgets the one on `before`, the mirror as the run started with it. One
/// another phase of the same run stored since stays.
///
/// Best-effort: without it the next tick only asks too early.
pub(crate) async fn remember(ctx: &AppContext, uid: &Uid, before: &ExternalMirror, until: Option<SystemTime>) {
    let until = until.map(|at| at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()));
    if until == before.rate_limited_until {
        return;
    }
    let stored = access::update_mirror_if(
        ctx.backend().as_ref(),
        &ctx.cipher,
        uid,
        &before.id,
        "rate limit",
        |mirror| {
            // A limit is of one token at one address, and an edit may have
            // changed either while the pass ran.
            if mirror.token.expose() != before.token.expose() || mirror.remote_url != before.remote_url {
                return Ok(false);
            }
            if until.is_none() && mirror.rate_limited_until != before.rate_limited_until {
                return Ok(false);
            }
            mirror.rate_limited_until = until;
            Ok(true)
        },
    )
    .await;
    if let Err(e) = stored {
        warn!(repo = %uid, mirror = %before.id, error = %without_contents(&e), "couldn't record the forge's rate limit");
    }
}
