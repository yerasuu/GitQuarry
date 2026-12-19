//! Password checks as the async server runs them: off the runtime's worker
//! threads and a few at a time. One Argon2id verification costs 64 MiB and
//! hundreds of milliseconds of CPU (see `gitquarry_auth_crypto::password`),
//! so run inline on a worker it stalls every other request scheduled there,
//! and a burst of unauthenticated guesses could otherwise claim as many
//! 64 MiB blocks as it sends requests.

use gitquarry_auth_crypto::password;
use std::sync::LazyLock;
use tokio::sync::Semaphore;

/// Upper bound on verifications running at once, whatever the core count:
/// memory, not CPU, is what a burst exhausts first.
const MAX_CONCURRENT_VERIFICATIONS: usize = 4;

static VERIFICATIONS: LazyLock<Semaphore> = LazyLock::new(|| {
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    Semaphore::new(cores.clamp(1, MAX_CONCURRENT_VERIFICATIONS))
});

/// [`password::verify_password`] on the blocking pool, queued behind a
/// process-wide limit. `false` whenever the check could not run, as for a
/// wrong password: a failure here must never let a request through.
pub async fn verify_password(attempt: &str, hash: &str) -> bool {
    let Ok(_permit) = VERIFICATIONS.acquire().await else {
        return false;
    };
    let (attempt, hash) = (attempt.to_owned(), hash.to_owned());
    tokio::task::spawn_blocking(move || password::verify_password(&attempt, &hash))
        .await
        .unwrap_or(false)
}

/// [`verify_password`] against `hash`, or against
/// [`password::DUMMY_HASH`] when there is none, so an unknown account or
/// one without a password costs the same work as a wrong password and
/// response time doesn't tell them apart. `true` only for a real hash that
/// matched.
pub async fn verify_or_dummy(attempt: &str, hash: Option<&str>) -> bool {
    match hash {
        Some(hash) => verify_password(attempt, hash).await,
        None => {
            verify_password(attempt, password::DUMMY_HASH.as_str()).await;
            false
        }
    }
}
