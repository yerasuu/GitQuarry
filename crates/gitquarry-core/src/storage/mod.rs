pub mod audit;
mod auth_cache;
pub mod commit_sig;
mod deadline;
pub mod entities;
pub mod history;
pub mod lfs_locks;
pub mod merge_requests;
pub mod remote;
pub mod removal;
pub mod search_index;
pub mod settings;
pub mod thread;
pub mod token_audit;
pub mod uid;
pub(crate) mod uncached;
pub(crate) mod undecodable;

use crate::config::BucketConfig;
use std::sync::Arc;

/// Every repo lives under this top-level S3 prefix — `repos/<owner>/<name>`,
/// not `<owner>/<name>` at the bucket root — so a repo's namespace (a
/// username or group, both fairly free-form) can never collide with `.conf/`
/// (server-wide config) or any other reserved bucket-root folder: the two
/// live under disjoint prefixes by construction, not by a name blocklist.
pub const REPOS_PREFIX: &str = "repos";

/// Shared root for every bucket-side lookup/hint index — pubkey, email,
/// namespace (in `auth::access`), plus repo-name and reverse uid indexes
/// (in `storage::settings`). Lives here, not in `auth::access`, because
/// more than one module needs it.
pub const INDEX_PREFIX: &str = ".conf/index";

// The storage backend abstraction (`Backend`, `Cas`, `build_backend`) and
// the encrypted-JSON primitives (`get_json`/`put_json`/etc) now live in the
// `s3db` crate — re-exported here so every existing call site keeps working
// unchanged.
pub use s3db::{Backend, Cas, get_json, list_all_keys, put_json};

/// Builds the right [`Backend`] for `cfg` — the single place that turns
/// local `gitquarry.toml` config into a live storage connection. `Err` for
/// a driver section the engine can't construct (a malformed endpoint, an
/// unreadable local path); the caller reports it against the config file it
/// came from.
///
/// Wraps the raw driver in `s3db`'s resilience stack (concurrency caps,
/// retry/backoff, circuit breaker, cross-request LRU cache — one call per
/// process, so its cache and circuit-breaker state are shared by every
/// request, not rebuilt per request) rather than handing back the bare
/// driver: this is the only place that stack gets attached, so a caller
/// can't accidentally bypass it by calling `s3db::build_backend` directly.
/// Reads of authentication and permission objects are cached for about two
/// seconds whatever `resilience.cache.ttl` says (less if it is lower), see
/// [`auth_cache`].
/// Metrics are a [`s3db::NoopMetrics`] sink for now — nothing in gitquarry
/// reads `MeteredBackend`'s counters yet.
///
/// The returned `spool` is `Some` for a remote driver. Only the long-lived
/// server drives its `recover_pending`; a short-lived process (a git hook, a
/// CLI command) just writes through it, and the server's sweep adopts
/// whatever such a process left behind.
///
/// The cache is always in memory here, whatever `resilience.cache.backing`
/// says: s3db wipes an on-disk cache dir when it builds over it and then
/// writes its own entries there, so a hook or a CLI command run beside the
/// server would empty the server's cache and leave it files it never wrote.
/// The server alone uses the configured backing, through
/// [`build_server_backend`].
pub fn build_backend(cfg: &BucketConfig) -> anyhow::Result<s3db::ResilientBackend> {
    let mut resilience = cfg.resilience.clone();
    resilience.cache.backing = s3db::CacheBacking::Memory;
    build_with(cfg, resilience)
}

/// [`build_backend`] with the configured cache backing, for the one
/// long-running server process.
///
/// The caller must own an on-disk cache dir alone for as long as the
/// backend lives (the server holds a lock on it): s3db empties it here.
pub fn build_server_backend(cfg: &BucketConfig) -> anyhow::Result<s3db::ResilientBackend> {
    build_with(cfg, cfg.resilience.clone())
}

fn build_with(cfg: &BucketConfig, resilience: s3db::ResilienceConfig) -> anyhow::Result<s3db::ResilientBackend> {
    let raw = match &cfg.backend {
        // Left bare: it is recognized below by its type, and a local disk has
        // no peer that can go silent.
        s3db::BackendConfig::Local(_) => s3db::build_backend(&cfg.backend)?,
        s3db::BackendConfig::S3(_) | s3db::BackendConfig::R2(_) => {
            Arc::new(deadline::DeadlineBackend::new(s3db::build_backend(&cfg.backend)?))
        }
    };
    // `s3db::build_resilient_backend`'s layers in its order, put together here
    // because it takes one cache with one TTL and `auth_cache` needs two.
    let is_local = raw.as_any().is::<s3db::LocalBackend>();
    let throttled = Arc::new(s3db::ThrottledBackend::new(raw, &resilience));
    let retried = Arc::new(s3db::RetryBackend::new(
        throttled,
        resilience.max_retries,
        resilience.base_backoff,
    ));
    let cached = auth_cache::cached(retried, resilience.cache);
    // A local driver never leaves a write's outcome unknown, so it needs no spool.
    let spool = (!is_local).then(|| {
        Arc::new(s3db::SpooledBackend::new(
            Arc::clone(&cached),
            resilience.local_dir.join("spool"),
        ))
    });
    let spooled = match &spool {
        Some(spool) => Arc::clone(spool) as Arc<dyn Backend>,
        None => cached,
    };
    Ok(s3db::ResilientBackend {
        backend: Arc::new(s3db::MeteredBackend::new(spooled, Arc::new(s3db::NoopMetrics))),
        spool,
    })
}

/// Whether `key` is in the bucket at this moment. Asked with a LIST, which no
/// read cache answers: a `get` may repeat what this request already read, or
/// miss what another process wrote in the last seconds, and a check made again
/// after a write is there to see exactly that.
pub(crate) async fn is_stored(backend: &dyn Backend, key: &str) -> anyhow::Result<bool> {
    let found = backend.list_prefix(key).await?;
    Ok(found.iter().any(|(stored, _size)| stored == key))
}

/// Delay before a CAS-conflict retry, exponential (capped) with a little
/// jitter — every counter/get-modify-put retry loop in this codebase used to
/// retry immediately with no delay at all (`storage::issues::next_issue_number`
/// and its half-dozen siblings), which just means every contending writer
/// hammers the same key back-to-back under real contention instead of
/// spreading out. Deliberately small: this smooths out a handful of
/// concurrent writers, it isn't real backpressure — a loop that still
/// exhausts its attempt cap under this delay was going to fail either way.
pub async fn cas_retry_backoff(attempt: u32) {
    use std::time::Duration;
    const BASE: Duration = Duration::from_millis(15);
    const MAX: Duration = Duration::from_millis(400);
    let backoff = BASE.saturating_mul(1u32 << attempt.min(6)).min(MAX);
    let jitter = Duration::from_millis(rand::random::<u64>() % 15);
    tokio::time::sleep(backoff + jitter).await;
}
