//! Shared state for every federation web handler — this crate's own,
//! deliberately unrelated to `gitquarry-core`'s `AppContext` (no shared
//! type between the two processes beyond `gitquarry-wire`'s DTOs).

use crate::core_client::CoreClient;
use crate::gossip::GossipTable;
use crate::rate_limit::{PeerOverrides, PeerRateLimiter};
use crate::validate::PeerTransport;
use anyhow::{Result, bail};
use axum::body::Bytes;
use gitquarry_wire::RepoSummary;
use s3db::{Backend, BackendConfig, Cipher};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct FederationState {
    pub backend: Arc<dyn Backend>,
    pub cipher: Arc<Cipher>,
    pub core: CoreClient,
    /// The storage config, kept for [`bucket_label`]. Never served on an anonymous route.
    pub backend_config: BackendConfig,
    /// Gossip candidates (section 5) — separate from the `Peer` collection
    /// in `backend`/`cipher`'s storage: this is in-memory-only, unverified
    /// until independently checked, never itself browsable/forkable.
    pub gossip: Arc<GossipTable>,
    /// `None` unless `gitquarry-federation.toml` sets both
    /// `own_web_base_url`/`own_git_base_url` — gossip bootstrap/outbound
    /// announce needs a `(name, web_base_url, git_base_url)` to tell other
    /// instances about *this* one; without it this instance can still
    /// answer incoming announces, just never initiate its own.
    pub self_announce: Option<crate::gossip::GossipCandidateWire>,
    pub rate_limiter: Arc<PeerRateLimiter>,
    pub rate_limit_public_max: u32,
    pub rate_limit_public_window: Duration,
    pub rate_limit_token_max: u32,
    pub rate_limit_token_window: Duration,
    /// `config::Config::rate_limit_peer_override_by_ip` — see that field's
    /// own doc comment on the attribution tradeoff this toggles.
    pub rate_limit_peer_override_by_ip: bool,
    pub peer_overrides: Arc<PeerOverrides>,
    /// `config::Config::peer_transport`, passed to every peer validation and
    /// outbound peer call.
    pub peer_transport: PeerTransport,
    pub peer_repos: Arc<PeerReposCache>,
}

/// How long a linked peer's `/_api/repos` answer is served again before it is
/// fetched anew.
const PEER_REPOS_TTL: Duration = Duration::from_secs(60);

/// How long a peer whose fetch failed is left alone before it is dialed again,
/// doubled for each failure in a row up to [`PEER_REPOS_TTL`]: one bad moment
/// costs a peer its place on the index for seconds, and one that stays down
/// (each dial may hold a view up to the request timeout) is dialed once per
/// TTL at most.
const PEER_REPOS_RETRY: Duration = Duration::from_secs(5);

/// How long `/_internal-out/peer-repos`'s whole answer is served again before
/// the peers are read anew. Short, since a ban that doesn't go through
/// [`PeerReposCache::forget`] (a sister's, learned at reconciliation) shows
/// only once this runs out.
const PEER_REPOS_VIEW_TTL: Duration = Duration::from_secs(10);

/// How long a failure to build that answer is repeated to further views. Views
/// build one at a time, so without it each would wait in turn for a bucket
/// that isn't answering.
const PEER_REPOS_VIEW_RETRY: Duration = Duration::from_secs(2);

/// Each linked peer's last `/_api/repos` answer, and the
/// `/_internal-out/peer-repos` answer built from them: core calls it on every
/// anonymous index and search view, which would otherwise make each view
/// read every peer from storage and download every peer's whole list. A
/// failed fetch is remembered too, for less ([`PEER_REPOS_RETRY`]), so an
/// unreachable peer isn't dialed again on every view either.
#[derive(Default)]
pub struct PeerReposCache {
    inner: RwLock<HashMap<String, CachedRepos>>,
    /// Held while the answer is built, so a burst of views on an expired
    /// answer builds it once and the rest wait for it.
    view: tokio::sync::Mutex<Option<CachedView>>,
    /// Bumped by [`PeerReposCache::forget`]; an answer built before is stale.
    generation: AtomicU64,
}

struct CachedView {
    built: Instant,
    generation: u64,
    /// `None` if building it failed.
    body: Option<Bytes>,
}

struct CachedRepos {
    web_base_url: String,
    fetched: Instant,
    /// Fetches failed in a row; `repos` is empty unless it is 0.
    failures: u32,
    repos: Vec<RepoSummary>,
}

impl CachedRepos {
    fn is_fresh(&self) -> bool {
        let keep = match self.failures.checked_sub(1) {
            None => PEER_REPOS_TTL,
            Some(repeated) => PEER_REPOS_RETRY
                .saturating_mul(2u32.saturating_pow(repeated))
                .min(PEER_REPOS_TTL),
        };
        self.fetched.elapsed() < keep
    }
}

impl PeerReposCache {
    /// What to show for `peer` without dialing it: its list, if fetched from
    /// `web_base_url` less than [`PEER_REPOS_TTL`] ago, or an empty one while
    /// a failed fetch is too recent to try again. `None` means dial it; a
    /// peer re-pointed elsewhere starts over.
    pub fn get(&self, peer: &str, web_base_url: &str) -> Option<Vec<RepoSummary>> {
        let map = self.inner.read().expect("peer repos cache lock poisoned");
        map.get(peer)
            .filter(|c| c.web_base_url == web_base_url && c.is_fresh())
            .map(|c| c.repos.clone())
    }

    /// The cached answer, or the one `build` makes, kept for
    /// [`PEER_REPOS_VIEW_TTL`] unless [`Self::forget`] is called meanwhile.
    /// One `build` runs at a time: callers that arrive while it runs wait and
    /// take its answer.
    ///
    /// # Errors
    ///
    /// Whatever `build` failed with, or, for [`PEER_REPOS_VIEW_RETRY`] after
    /// that, that it did.
    pub async fn view<F: Future<Output = Result<Bytes>>>(&self, build: impl FnOnce() -> F) -> Result<Bytes> {
        let mut view = self.view.lock().await;
        let generation = self.generation.load(Ordering::Acquire);
        if let Some(cached) = view.as_ref().filter(|v| v.generation == generation) {
            match &cached.body {
                Some(body) if cached.built.elapsed() < PEER_REPOS_VIEW_TTL => return Ok(body.clone()),
                None if cached.built.elapsed() < PEER_REPOS_VIEW_RETRY => {
                    bail!("the peers couldn't be read a moment ago")
                }
                _ => {}
            }
        }
        let built = build().await;
        *view = Some(CachedView {
            built: Instant::now(),
            generation,
            body: built.as_ref().ok().cloned(),
        });
        built
    }

    /// Makes the next view read the peers again: for a change to them made
    /// on this instance (a link, a ban), which shouldn't wait out the TTL.
    /// Doesn't wait for an answer being built; that one is stale on arrival.
    pub fn forget(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn put(&self, peer: String, web_base_url: String, repos: Vec<RepoSummary>) {
        let mut map = self.inner.write().expect("peer repos cache lock poisoned");
        map.insert(
            peer,
            CachedRepos {
                web_base_url,
                fetched: Instant::now(),
                failures: 0,
                repos,
            },
        );
    }

    /// Records that `peer` couldn't be fetched from `web_base_url`, which
    /// holds back the next dial ([`PEER_REPOS_RETRY`]).
    pub fn put_failure(&self, peer: String, web_base_url: String) {
        let mut map = self.inner.write().expect("peer repos cache lock poisoned");
        let before = map
            .get(&peer)
            .filter(|c| c.web_base_url == web_base_url)
            .map_or(0, |c| c.failures);
        map.insert(
            peer,
            CachedRepos {
                web_base_url,
                fetched: Instant::now(),
                failures: before.saturating_add(1),
                repos: Vec::new(),
            },
        );
    }
}

pub type State_ = axum::extract::State<Arc<FederationState>>;

/// The physical storage identifier (`LocalParams`/`S3Params`/etc.'s own
/// `bucket` field) — every driver's config shares that field name
/// specifically so a caller doesn't need a driver-specific match beyond
/// picking the field. Used as the gossip self-announce name, which peers
/// match against; it must never reach an anonymous response (a local
/// bucket's value is the server's absolute path).
pub fn bucket_label(cfg: &BackendConfig) -> &str {
    match cfg {
        BackendConfig::S3(p) => &p.bucket,
        BackendConfig::R2(p) => &p.bucket,
        BackendConfig::Local(p) => &p.bucket,
    }
}
