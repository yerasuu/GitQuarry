//! Read-modify-write on a record every publish of one owner or one package
//! writes: the owner's quota usage and the package's version count.
//!
//! s3db's `Collection::update` gives up after `s3db::MAX_UPDATE_ATTEMPTS`
//! (8) lost compare-and-swaps with a plain error. One publish writes the
//! usage counter up to twice, so a few dozen publishes of one owner at once
//! are enough to make a publish lose it eight times, and that error would
//! reach the client as a 500. Each lost swap means another writer's
//! succeeded, so the herd always makes progress; this loop only has to keep
//! retrying for as long as the herd lasts.

use anyhow::Result;
use s3db::{Backend, Cas, Cipher, Collection, Update};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::time::Duration;

/// Enough for a herd of a few hundred publishes on one record, each losing
/// to every other one's writes; at the backoff below it gives up after a
/// few seconds rather than holding a request open indefinitely.
const MAX_ATTEMPTS: u32 = 64;
const BASE_BACKOFF: Duration = Duration::from_millis(5);
/// Caps the backoff at 16 times `BASE_BACKOFF`.
const MAX_BACKOFF_DOUBLINGS: u32 = 4;

/// The record kept changing under every attempt: the request was refused
/// for load, not for anything in it, so retrying it is the answer. Carries
/// no key, so it can be shown to a client.
#[derive(Debug)]
pub(crate) struct Contended;

impl fmt::Display for Contended {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("too many concurrent publishes for this owner or package")
    }
}

impl std::error::Error for Contended {}

/// `Collection::update`'s contract (`mutate` sees the stored value, or the
/// default when there is none, and must be a pure function of it, since it
/// runs again after every lost swap), with a retry budget sized for a hot
/// record.
///
/// # Errors
///
/// Whatever `mutate` returns, unwrapped; [`Contended`] once the budget is
/// spent; or a storage failure, never retried here (a failed write may
/// still have landed, and applying a mutation twice would miscount).
pub(crate) async fn update<T, F>(
    collection: &Collection,
    backend: &dyn Backend,
    cipher: &Cipher,
    name: &str,
    mut mutate: F,
) -> Result<T>
where
    T: Clone + Serialize + DeserializeOwned + Default,
    F: FnMut(&mut T) -> Result<Update>,
{
    for attempt in 0..MAX_ATTEMPTS {
        let (stored, etag) = collection.get_or_default::<T>(backend, cipher, name).await?;
        let mut next = stored.clone();
        if mutate(&mut next)? == Update::Keep {
            return Ok(stored);
        }
        match collection.put(backend, cipher, name, &next, etag.as_deref()).await? {
            Cas::Ok => return Ok(next),
            Cas::Conflict => tokio::time::sleep(backoff(attempt)).await,
        }
    }
    Err(Contended.into())
}

/// Full jitter, so writers that lost together don't retry together. Each
/// `RandomState` is keyed afresh, which is randomness enough for spreading
/// retries and needs no RNG dependency.
fn backoff(attempt: u32) -> Duration {
    let ceiling = BASE_BACKOFF * (1 << attempt.min(MAX_BACKOFF_DOUBLINGS));
    let fraction = RandomState::new().hash_one(attempt) as f64 / u64::MAX as f64;
    ceiling.mul_f64(fraction)
}
