//! Shared state for every federation web handler — this crate's own,
//! deliberately unrelated to `gitquarry-core`'s `AppContext` (no shared
//! type between the two processes beyond `gitquarry-wire`'s DTOs).

use crate::core_client::CoreClient;
use crate::gossip::GossipTable;
use crate::peer_repos::PeerReposCache;
use crate::rate_limit::{PeerOverrides, PeerRateLimiter};
use crate::validate::PeerTransport;
use s3db::{Backend, Cipher};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
pub struct FederationState {
    pub backend: Arc<dyn Backend>,
    pub cipher: Arc<Cipher>,
    pub core: CoreClient,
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

impl FederationState {
    /// Drops everything held in memory about the peers, so that a change this
    /// process made to one (a ban above all) shows in the next answer instead
    /// of once each copy runs out. What decides whether a peer may do something
    /// reads its record every time and doesn't depend on this.
    pub async fn forget_peers(&self) {
        self.gossip.forget_peers().await;
        self.peer_overrides.forget().await;
        self.peer_repos.forget();
    }
}

pub type State_ = axum::extract::State<Arc<FederationState>>;
