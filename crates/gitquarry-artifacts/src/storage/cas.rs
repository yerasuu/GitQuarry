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

/// How long one update keeps retrying. The budget is time, not a count of
/// attempts, because what a loser waits for is the herd ahead of it, and
/// that is finite: at most `max_concurrent_publishes` publishes run at once
/// (`state::ArtifactsState`), each writes a hot record at most twice (take,
/// then give back), and every lost swap is another writer's landed write. A
/// herd of `H` therefore puts at most `2H` writes on the record, after which
/// nothing is left to lose to. A count of attempts can run out while the
/// herd is still draining: 64 sleeps of at most 80 ms cover about 2.5 s,
/// and 48 publishers on one owner, on local redb with the CPU and the disk
/// saturated, kept single updates losing for up to 73 attempts and 15 s
/// (#248). A minute is four times that worst case, measured with 384
/// publishers sharing four cores (far above `max_concurrent_publishes`,
/// default 4), and well inside npm's own five-minute
/// [`fetch-timeout`](https://docs.npmjs.com/cli/v10/using-npm/config#fetch-timeout).
const DEADLINE: Duration = Duration::from_secs(60);
const BASE_BACKOFF: Duration = Duration::from_millis(5);
/// Caps one sleep at 80 ms. A longer cap was tried and spread the herd no
/// better (as many lost swaps per update) while making each update slower.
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
/// runs again after every lost swap), retrying lost swaps for up to
/// [`DEADLINE`] instead of s3db's eight attempts.
///
/// # Errors
///
/// Whatever `mutate` returns, unwrapped; [`Contended`] once [`DEADLINE`]
/// has passed; or a storage failure, never retried here (a failed write may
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
    let give_up = tokio::time::Instant::now() + DEADLINE;
    let mut attempt = 0;
    loop {
        let (stored, etag) = collection.get_or_default::<T>(backend, cipher, name).await?;
        let mut next = stored.clone();
        if mutate(&mut next)? == Update::Keep {
            return Ok(stored);
        }
        match collection.put(backend, cipher, name, &next, etag.as_deref()).await? {
            Cas::Ok => return Ok(next),
            Cas::Conflict => {
                let wake = tokio::time::Instant::now() + backoff(attempt);
                if wake >= give_up {
                    return Err(Contended.into());
                }
                tokio::time::sleep_until(wake).await;
                attempt += 1;
            }
        }
    }
}

/// Full jitter, so writers that lost together don't retry together. Each
/// `RandomState` is keyed afresh, which is randomness enough for spreading
/// retries and needs no RNG dependency.
fn backoff(attempt: u32) -> Duration {
    let ceiling = BASE_BACKOFF * (1 << attempt.min(MAX_BACKOFF_DOUBLINGS));
    let fraction = RandomState::new().hash_one(attempt) as f64 / u64::MAX as f64;
    ceiling.mul_f64(fraction)
}
