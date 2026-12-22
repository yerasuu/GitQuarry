//! Per-peer inbound rate limiting (section 6) — two independent buckets,
//! same in-memory sliding-window shape the single-binary predecessor's
//! `LoginAttempts` already used for failed-login tracking: simple, resets
//! on restart, no new dependency (this workspace has no
//! `governor`/`tower::limit` crate today).
//!
//! **The caller IP this keys "public" requests by is never a
//! cryptographic guarantee.** This binary's own loopback bind
//! (`gitquarry-federation.toml`'s `listen`) is never reachable except
//! through `gitquarry-core`'s proxy (`webui::federation_proxy`'s own doc
//! comment) — core forwards the real client address as
//! `X-Forwarded-For`, and every rate-limit check here trusts that header
//! over its own `ConnectInfo` (which would otherwise just see core's own
//! loopback address on every request, useless for this purpose). Same
//! trust boundary as `X-Internal-Token` itself: this only works because
//! core is the sole caller of this bind address at all.
//!
//! `Peer::rate_limit_override` attribution (matching a caller's IP against
//! a *linked* peer's own `web_base_url`/`git_base_url` host) is a
//! heuristic on top of that already-approximate IP, not a second
//! cryptographic check — see the open question in
//! `docs/federation-binary-split-concept.md`'s own closing section.
//!
//! Every public request passes here before anything else, refused or not,
//! so nothing here may read storage per request: the overrides come from
//! [`PeerOverrides`], and a bearer token is only looked up while the caller
//! hasn't spent the public ceiling on tokens that resolve to nothing.

use crate::access;
use s3db::{Backend, Cipher};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Attempts {
    by_key: HashMap<String, Vec<Instant>>,
    last_sweep: Option<Instant>,
}

#[derive(Default)]
struct Bucket {
    inner: Mutex<Attempts>,
}

impl Bucket {
    /// `true` if `key` is still under `max` requests within `window` —
    /// records this attempt either way isn't right: only a request that's
    /// actually let through counts against the window, otherwise a caller
    /// stuck at the ceiling would never recover once new attempts keep
    /// evicting old ones from the retained set. Records only on success.
    fn check(&self, key: &str, max: u32, window: Duration) -> bool {
        self.with_attempts(key, window, |attempts, now| {
            if attempts.len() as u32 >= max {
                return false;
            }
            attempts.push(now);
            true
        })
    }

    /// Whether [`Self::check`] would let `key` through now, recording nothing.
    fn has_room(&self, key: &str, max: u32, window: Duration) -> bool {
        self.with_attempts(key, window, |attempts, _| (attempts.len() as u32) < max)
    }

    fn with_attempts<R>(&self, key: &str, window: Duration, f: impl FnOnce(&mut Vec<Instant>, Instant) -> R) -> R {
        let now = Instant::now();
        let mut inner = self.inner.lock().expect("rate limit bucket lock poisoned");
        // Swept at most once per window so the map only ever holds keys seen
        // within roughly the last two windows — otherwise every distinct
        // caller IP ever seen stays resident until restart.
        if inner.last_sweep.is_none_or(|last| now.duration_since(last) >= window) {
            inner.by_key.retain(|_, attempts| {
                attempts.retain(|t| now.duration_since(*t) < window);
                !attempts.is_empty()
            });
            inner.last_sweep = Some(now);
        }
        let attempts = inner.by_key.entry(key.to_string()).or_default();
        attempts.retain(|t| now.duration_since(*t) < window);
        f(attempts, now)
    }
}

/// The two independent buckets section 6 calls for — public/unauthenticated
/// (keyed by caller IP) and authenticated (keyed by resolved token owner).
/// A peer's own `rate_limit_override` (looked up by the caller before
/// calling [`Self::check_public`]) replaces `max` for that one check, never
/// `window` — only the ceiling is peer-specific.
#[derive(Default)]
pub struct PeerRateLimiter {
    public: Bucket,
    token: Bucket,
    /// Bearer tokens that resolved to nothing, keyed like `public`.
    unresolved: Bucket,
}

impl PeerRateLimiter {
    pub fn check_public(&self, key: &str, max: u32, window: Duration) -> bool {
        self.public.check(key, max, window)
    }

    pub fn check_token(&self, key: &str, max: u32, window: Duration) -> bool {
        self.token.check(key, max, window)
    }

    /// Whether a bearer token from `client` is still worth a storage lookup:
    /// `false` once `client` has sent `max` tokens within `window` that
    /// resolved to nothing ([`Self::record_unresolved_token`]). Past that its
    /// requests are public ones, whatever token they carry — a real token
    /// sent from the same address included, until the window frees up.
    pub fn may_look_up_token(&self, client: &str, max: u32, window: Duration) -> bool {
        self.unresolved.has_room(client, max, window)
    }

    pub fn record_unresolved_token(&self, client: &str, max: u32, window: Duration) {
        self.unresolved.check(client, max, window);
    }
}

/// How long the linked peers' `rate_limit_override`s are reused before
/// storage is read again. `/_peers` drops them at once
/// ([`PeerOverrides::forget`]); this bounds how stale they get otherwise.
const PEER_OVERRIDES_TTL: Duration = Duration::from_secs(30);

/// Each linked peer's `rate_limit_override`, by the hosts of its URLs, read
/// from storage at most once per [`PEER_OVERRIDES_TTL`] however many
/// requests ask at once. A read that fails is kept as "no overrides" for the
/// same time, so a storage outage isn't hit once per request either.
#[derive(Default)]
pub struct PeerOverrides {
    inner: tokio::sync::RwLock<Option<LoadedOverrides>>,
}

struct LoadedOverrides {
    loaded: Instant,
    /// Every linked peer's hosts, `None` for a peer without an override.
    by_host: HashMap<String, Option<u32>>,
}

impl PeerOverrides {
    /// The override of the linked peer whose web or git URL host is `ip`.
    pub async fn for_ip(&self, backend: &dyn Backend, cipher: &Cipher, ip: &str) -> Option<u32> {
        {
            let cached = self.inner.read().await;
            if let Some(loaded) = cached.as_ref().filter(|l| l.loaded.elapsed() < PEER_OVERRIDES_TTL) {
                return loaded.by_host.get(ip).copied().flatten();
            }
        }
        let mut cached = self.inner.write().await;
        // Another caller may have reloaded while this one waited for the lock.
        if let Some(loaded) = cached.as_ref().filter(|l| l.loaded.elapsed() < PEER_OVERRIDES_TTL) {
            return loaded.by_host.get(ip).copied().flatten();
        }
        let by_host = load_overrides(backend, cipher).await;
        let found = by_host.get(ip).copied().flatten();
        *cached = Some(LoadedOverrides {
            loaded: Instant::now(),
            by_host,
        });
        found
    }

    /// Drops what was read, so the next request reads the overrides again:
    /// for a change made on this instance, which shouldn't wait out the TTL.
    pub async fn forget(&self) {
        *self.inner.write().await = None;
    }
}

async fn load_overrides(backend: &dyn Backend, cipher: &Cipher) -> HashMap<String, Option<u32>> {
    let peers = match access::list_all_peers(backend, cipher).await {
        Ok(peers) => peers,
        Err(e) => {
            tracing::warn!(target: "gitquarry_federation::rate_limit", error = %format!("{e:#}"), "couldn't read the peers' rate limit overrides");
            return HashMap::new();
        }
    };
    let mut by_host = HashMap::with_capacity(peers.len() * 2);
    // Sorted by name and inserted last to first, so where two peers share a
    // host the first name wins, with or without an override of its own.
    for peer in peers.iter().rev() {
        by_host.insert(url_host(&peer.git_base_url).to_string(), peer.rate_limit_override);
        by_host.insert(url_host(&peer.web_base_url).to_string(), peer.rate_limit_override);
    }
    by_host
}

/// Extracts the host portion of a peer's stored base URL — no general URL
/// parser (this workspace has none), just enough to strip a scheme and a
/// trailing `:port`/path for the plain string comparison against a
/// caller's IP.
fn url_host(url: &str) -> &str {
    let rest = url.split("://").nth(1).unwrap_or(url);
    rest.split(['/', ':']).next().unwrap_or(rest)
}
