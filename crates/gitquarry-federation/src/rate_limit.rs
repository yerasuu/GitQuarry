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
//! what a *linked* peer's own `web_base_url`/`git_base_url` host resolves
//! to) is a heuristic on top of that already-approximate IP, not a second
//! cryptographic check — see the open question in
//! `docs/federation-binary-split-concept.md`'s own closing section. A peer
//! is matched by address because nothing else identifies it here: its
//! public calls carry no credential of its own.
//!
//! Every public request passes here before anything else, refused or not,
//! so nothing here may read storage per request: the overrides come from
//! [`PeerOverrides`], and a bearer token is only looked up while the caller
//! hasn't spent the public ceiling on tokens that resolve to nothing, or if it
//! resolved a short while ago ([`RecentTokens`]).

use crate::access;
use crate::validate::PeerTransport;
use gitquarry_wire::address::classify;
use gitquarry_wire::without_contents;
use s3db::{Backend, Cipher};
use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::TryLockError;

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
    ///
    /// The request counts as `cost` of them, or as the whole of `max` when it
    /// costs more, so that no ceiling makes one kind of request impossible.
    fn check(&self, key: &str, cost: u32, max: u32, window: Duration) -> bool {
        self.with_attempts(key, window, |attempts, now| {
            let cost = cost.clamp(1, max.max(1)) as usize;
            if attempts.len() + cost > max as usize {
                return false;
            }
            attempts.extend(std::iter::repeat_n(now, cost));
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

/// How long after a token last resolved it is still looked up from an address
/// that spent its share of unknown ones.
const RECENT_TOKEN_TTL: Duration = Duration::from_secs(10 * 60);

/// Tokens remembered at once: past it the one used longest ago makes room.
const MAX_RECENT_TOKENS: usize = 1024;

/// Tokens that resolved lately, by [`access::hash_token`], so that whoever sends
/// unknown ones can't lock out those who share its address. Being in here only
/// lets a token be looked up: it opens nothing by itself, so a revoked or
/// expired one stops working as soon as it does anywhere else.
#[derive(Default)]
struct RecentTokens {
    last_resolved: Mutex<HashMap<String, tokio::time::Instant>>,
}

impl RecentTokens {
    fn remember(&self, hash: String) {
        let now = tokio::time::Instant::now();
        let mut recent = self.last_resolved.lock().expect("recent tokens lock poisoned");
        if recent.len() >= MAX_RECENT_TOKENS && !recent.contains_key(&hash) {
            let oldest = recent.iter().min_by_key(|(_, at)| **at).map(|(hash, _)| hash.clone());
            if let Some(oldest) = oldest {
                recent.remove(&oldest);
            }
        }
        recent.insert(hash, now);
    }

    fn forget(&self, hash: &str) {
        self.last_resolved
            .lock()
            .expect("recent tokens lock poisoned")
            .remove(hash);
    }

    fn contains(&self, hash: &str) -> bool {
        self.last_resolved
            .lock()
            .expect("recent tokens lock poisoned")
            .get(hash)
            .is_some_and(|at| at.elapsed() < RECENT_TOKEN_TTL)
    }
}

/// The two independent buckets section 6 calls for — public/unauthenticated
/// (keyed by caller IP) and authenticated (keyed by resolved token owner).
/// A peer's own `rate_limit_override` (looked up by the caller before
/// calling [`Self::check_public`]) replaces `max` for that one check, never
/// `window` — only the ceiling is peer-specific.
///
/// Every check takes the request's `cost`: how many calls to core it makes, 1
/// for one that makes a single call or none. The ceilings protect core, and
/// counting requests alone would let the dearest ones through at the price of
/// the cheapest.
#[derive(Default)]
pub struct PeerRateLimiter {
    public: Bucket,
    token: Bucket,
    /// Bearer tokens that resolved to nothing, keyed like `public`.
    unresolved: Bucket,
    recent_tokens: RecentTokens,
    /// Token creations on `/_account/tokens`, keyed by username. Apart from
    /// `token`, so that using the form can't lock the user's tokens out.
    token_form: Bucket,
}

impl PeerRateLimiter {
    pub fn check_public(&self, key: &str, cost: u32, max: u32, window: Duration) -> bool {
        self.public.check(key, cost, max, window)
    }

    pub fn check_token(&self, key: &str, cost: u32, max: u32, window: Duration) -> bool {
        self.token.check(key, cost, max, window)
    }

    pub fn check_token_form(&self, username: &str, cost: u32, max: u32, window: Duration) -> bool {
        self.token_form.check(username, cost, max, window)
    }

    /// Whether a bearer token from `client` is still worth a storage lookup:
    /// `false` once `client` has sent `max` tokens within `window` that
    /// resolved to nothing ([`Self::record_unresolved_token`]). Past that, only
    /// a token that resolved lately ([`Self::resolved_lately`]) is looked up
    /// until the window frees up. Any other may be a real one sent from the
    /// same address, so whoever asks must not be told that its token is wrong.
    pub fn may_look_up_token(&self, client: &str, max: u32, window: Duration) -> bool {
        self.unresolved.has_room(client, max, window)
    }

    pub fn record_unresolved_token(&self, client: &str, max: u32, window: Duration) {
        self.unresolved.check(client, 1, max, window);
    }

    /// Notes that the token with this [`access::hash_token`] resolved just now.
    pub(crate) fn remember_token(&self, hash: String) {
        self.recent_tokens.remember(hash);
    }

    /// For a token that resolves to nothing any more: from then on it is held
    /// to its address's share like any unknown one.
    pub(crate) fn forget_token(&self, hash: &str) {
        self.recent_tokens.forget(hash);
    }

    /// Whether the token with this [`access::hash_token`] resolved within
    /// [`RECENT_TOKEN_TTL`]. It may have been revoked since, so it still has to
    /// be looked up.
    pub(crate) fn resolved_lately(&self, hash: &str) -> bool {
        self.recent_tokens.contains(hash)
    }
}

/// How long the linked peers' `rate_limit_override`s are reused before
/// storage is read again. `/_peers` drops them at once
/// ([`PeerOverrides::forget`]); this bounds how stale they get otherwise.
const PEER_OVERRIDES_TTL: Duration = Duration::from_secs(30);

/// How long one reload may spend resolving the host names of the peers with
/// an override, all of them together. A peer answers for its own DNS, so a
/// name that is slow to resolve costs this much once per
/// [`PEER_OVERRIDES_TTL`], and only the request doing the reload waits.
const RESOLVE_BUDGET: Duration = Duration::from_secs(2);

/// Addresses one peer host name may carry its override to. The peer, not the
/// moderator who set the override, decides what its name resolves to.
const MAX_ADDRS_PER_HOST: usize = 8;

/// Each linked peer's `rate_limit_override`, by the caller key core sends for
/// the addresses its URLs resolve to, read from storage at most once per
/// [`PEER_OVERRIDES_TTL`] however many requests ask at once. A read that
/// fails is kept as "no overrides" for the same time, so a storage outage
/// isn't hit once per request either.
///
/// One request reloads at a time; the others keep the overrides read last
/// meanwhile, and only wait when there are none yet.
#[derive(Default)]
pub struct PeerOverrides {
    loaded: tokio::sync::RwLock<Option<LoadedOverrides>>,
    reload: tokio::sync::Mutex<()>,
    /// Bumped by [`Self::forget`], so a reload that read storage before the
    /// change doesn't put the old overrides back.
    generation: AtomicU64,
}

struct LoadedOverrides {
    loaded: Instant,
    /// Keyed like the caller key in `X-Forwarded-For` ([`client_key`]).
    by_client: HashMap<String, u32>,
}

impl LoadedOverrides {
    fn is_fresh(&self) -> bool {
        self.loaded.elapsed() < PEER_OVERRIDES_TTL
    }
}

impl PeerOverrides {
    /// The override of the linked peer whose web or git URL host resolves to
    /// `client`, a caller key as core's proxy sends it: an IPv4 address, or
    /// an IPv6 /64 (`2001:db8::/64`). Under [`PeerTransport::SecureOnly`] a
    /// name only carries the override to public addresses, as it is only
    /// dialed at those: one resolving to loopback or a private range would
    /// otherwise hand it to every caller core keys by its reverse proxy's
    /// address.
    pub async fn for_ip(
        &self,
        backend: &dyn Backend,
        cipher: &Cipher,
        transport: PeerTransport,
        client: &str,
    ) -> Option<u32> {
        let stale = match self.loaded.read().await.as_ref() {
            Some(loaded) if loaded.is_fresh() => return loaded.by_client.get(client).copied(),
            Some(loaded) => Some(loaded.by_client.get(client).copied()),
            None => None,
        };
        let reload = match (self.reload.try_lock(), stale) {
            (Ok(reload), _) => reload,
            (Err(TryLockError { .. }), Some(found)) => return found,
            (Err(TryLockError { .. }), None) => self.reload.lock().await,
        };
        // Another caller may have reloaded while this one waited for the lock.
        if let Some(loaded) = self.loaded.read().await.as_ref().filter(|l| l.is_fresh()) {
            return loaded.by_client.get(client).copied();
        }
        let generation = self.generation.load(Ordering::Acquire);
        let by_client = load_overrides(backend, cipher, transport).await;
        let found = by_client.get(client).copied();
        let mut loaded = self.loaded.write().await;
        if self.generation.load(Ordering::Acquire) == generation {
            *loaded = Some(LoadedOverrides {
                loaded: Instant::now(),
                by_client,
            });
        }
        drop(reload);
        found
    }

    /// Drops what was read, so the next request reads the overrides again:
    /// for a change made on this instance, which shouldn't wait out the TTL.
    pub async fn forget(&self) {
        let mut loaded = self.loaded.write().await;
        self.generation.fetch_add(1, Ordering::AcqRel);
        *loaded = None;
    }
}

async fn load_overrides(backend: &dyn Backend, cipher: &Cipher, transport: PeerTransport) -> HashMap<String, u32> {
    let peers = match access::list_open_peers(backend, cipher).await {
        Ok(peers) => peers,
        Err(e) => {
            tracing::warn!(target: "gitquarry_federation::rate_limit", error = %without_contents(&e), "couldn't read the peers' rate limit overrides");
            return HashMap::new();
        }
    };
    let mut lookups = tokio::task::JoinSet::new();
    // Only open ones: a banned peer is cut off everywhere, a raised ceiling included.
    for (order, peer) in peers.into_iter().enumerate() {
        let Some(max) = peer.rate_limit_override else {
            continue;
        };
        let hosts: BTreeSet<String> = [&peer.web_base_url, &peer.git_base_url]
            .into_iter()
            .filter_map(|url| url_host(url))
            .collect();
        for host in hosts {
            let name = peer.name.clone();
            lookups.spawn(async move { (order, max, resolve(&name, &host, transport).await) });
        }
    }
    let mut resolved = Vec::with_capacity(lookups.len());
    let all = async {
        while let Some(lookup) = lookups.join_next().await {
            if let Ok(lookup) = lookup {
                resolved.push(lookup);
            }
        }
    };
    if tokio::time::timeout(RESOLVE_BUDGET, all).await.is_err() {
        tracing::warn!(target: "gitquarry_federation::rate_limit", budget_secs = RESOLVE_BUDGET.as_secs(), "resolving the overridden peers' hosts ran out of time; the rest go without their override until the next reload");
    }
    // `list_open_peers` is sorted by name: where two peers with an override
    // share an address the first name wins.
    resolved.sort_by_key(|(order, _, _)| *order);
    let mut by_client = HashMap::with_capacity(resolved.len());
    for (_, max, addrs) in resolved {
        for addr in addrs {
            by_client.entry(client_key(addr)).or_insert(max);
        }
    }
    by_client
}

/// The host of a stored peer URL, brackets of an IPv6 literal included.
fn url_host(url: &str) -> Option<String> {
    reqwest::Url::parse(url.trim()).ok()?.host_str().map(str::to_string)
}

/// What `host` resolves to, or the address itself for a literal, which the
/// moderator chose and is kept whatever its range.
async fn resolve(peer: &str, host: &str, transport: PeerTransport) -> Vec<IpAddr> {
    if let Ok(ip) = host.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>() {
        return vec![ip];
    }
    match tokio::net::lookup_host((host, 0)).await {
        Ok(addrs) => addrs
            .map(|addr| addr.ip())
            .filter(|ip| transport == PeerTransport::AllowInsecure || classify(*ip).is_none())
            .take(MAX_ADDRS_PER_HOST)
            .collect(),
        Err(e) => {
            tracing::warn!(target: "gitquarry_federation::rate_limit", peer, host, error = %e, "couldn't resolve a peer's host; its rate limit override doesn't apply until it does");
            Vec::new()
        }
    }
}

/// The caller key core's proxy sends in `X-Forwarded-For` for a client at
/// `ip` (`gitquarry_core::api::limits::client`): an IPv4 address, IPv4-mapped
/// ones included, as itself, and an IPv6 address as its /64. Both sides must
/// agree, or an override never matches its peer.
fn client_key(ip: IpAddr) -> String {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("{}/64", Ipv6Addr::from(u128::from(v6) & !u128::from(u64::MAX))),
    }
}
