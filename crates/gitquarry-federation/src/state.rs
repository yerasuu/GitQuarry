//! Shared state for every federation web handler — this crate's own,
//! deliberately unrelated to `gitquarry-core`'s `AppContext` (no shared
//! type between the two processes beyond `gitquarry-wire`'s DTOs).

use crate::core_client::CoreClient;
use crate::gossip::GossipTable;
use crate::rate_limit::{PeerOverrides, PeerRateLimiter};
use crate::validate::PeerTransport;
use gitquarry_wire::RepoSummary;
use s3db::{Backend, BackendConfig, Cipher};
use std::collections::HashMap;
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

/// Each linked peer's last `/_api/repos` answer, for
/// `/_internal-out/peer-repos`: core calls it on every anonymous index and
/// search view, which would otherwise make each view download every peer's
/// whole list. A failed fetch is cached as empty too, so an unreachable peer
/// isn't dialed again on every view either.
#[derive(Default)]
pub struct PeerReposCache {
    inner: RwLock<HashMap<String, CachedRepos>>,
}

struct CachedRepos {
    web_base_url: String,
    fetched: Instant,
    repos: Vec<RepoSummary>,
}

impl PeerReposCache {
    /// `peer`'s cached list, if fetched from `web_base_url` less than
    /// [`PEER_REPOS_TTL`] ago; a peer re-pointed elsewhere starts over.
    pub fn get(&self, peer: &str, web_base_url: &str) -> Option<Vec<RepoSummary>> {
        let map = self.inner.read().expect("peer repos cache lock poisoned");
        map.get(peer)
            .filter(|c| c.web_base_url == web_base_url && c.fetched.elapsed() < PEER_REPOS_TTL)
            .map(|c| c.repos.clone())
    }

    pub fn put(&self, peer: String, web_base_url: String, repos: Vec<RepoSummary>) {
        let mut map = self.inner.write().expect("peer repos cache lock poisoned");
        map.insert(
            peer,
            CachedRepos {
                web_base_url,
                fetched: Instant::now(),
                repos,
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
