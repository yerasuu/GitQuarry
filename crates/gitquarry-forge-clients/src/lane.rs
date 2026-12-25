//! The queue a forge's requests wait in. GitHub's secondary limits count
//! per account, and every mirror sync builds a client of its own, so the
//! queue belongs to the forge and token and outlives the clients.

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// A lane no client holds is forgotten this long after its last write; by
/// then no write gap can still be running.
const IDLE: Duration = Duration::from_secs(60);

/// Holding it is the turn to send; the value is the end of the last
/// modifying request.
pub(crate) type Lane = tokio::sync::Mutex<Option<Instant>>;

/// Keyed by a digest, so the map keeps no copy of a token.
static LANES: LazyLock<Mutex<HashMap<[u8; 32], Arc<Lane>>>> = LazyLock::new(Mutex::default);

/// The lane shared by every client of this process that sends `token` to
/// the host of `api_base`.
pub(crate) fn lane(api_base: &str, token: &str) -> anyhow::Result<Arc<Lane>> {
    let origin = reqwest::Url::parse(api_base)?.origin().ascii_serialization();
    let key = Sha256::new()
        .chain_update(origin)
        .chain_update([0])
        .chain_update(token)
        .finalize()
        .into();
    let mut lanes = LANES.lock().unwrap_or_else(PoisonError::into_inner);
    lanes.retain(|_, lane| {
        Arc::strong_count(lane) > 1
            || lane
                .try_lock()
                .is_ok_and(|last| last.is_some_and(|at| at.elapsed() < IDLE))
    });
    Ok(lanes.entry(key).or_default().clone())
}
