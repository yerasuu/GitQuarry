//! `gitquarry-federation.toml` loading — a separate file from
//! `gitquarry-core`'s own `gitquarry.toml`, same env>cwd>gitroot>userglobal
//! resolution order through `gitquarry-config`, never through
//! `gitquarry-core`'s config module (this crate never depends on that
//! crate at all — see the workspace split doc).
//!
//! `bucket`/`passphrase` (this instance's own storage), `instance_name`
//! (what it is called elsewhere), `listen`
//! (federation's loopback bind), `core_internal_url`/`internal_token`
//! (reaching core's `/_internal/*`), plus (section 5, gossip discovery)
//! `seed_peers`/`gossip_interval_secs`/`auto_link_min_sources`/
//! `auto_link_min_age_secs` and the two `own_*_base_url` fields a gossip
//! announcement needs to tell another instance how to reach *this* one —
//! not in the doc's original sketch config, added here because nothing
//! else in this config identifies this instance's own public address.
//! `rate_limit_public_*`/`rate_limit_token_*` (section 6) size the two
//! independent buckets `rate_limit::PeerRateLimiter` enforces;
//! `rate_limit_peer_override_by_ip` toggles whether `Peer::rate_limit_override`
//! applies at all (see its own doc comment on the tradeoff).
//! `allow_insecure_peers` is the one opt-in for `http://` peers
//! ([`crate::validate::PeerTransport`]).

use crate::access::validate_new_peer_name;
use crate::validate::{PeerTransport, require_public_host, validate_git_base_url, validate_web_base_url};
use anyhow::{Context, Result, bail};
use gitquarry_config::{ConfigFile, Secret};
use gitquarry_wire::ipc::{AcceptedTokens, is_loopback_url, warn_cleartext_url};
use gitquarry_wire::shutdown::Grace;
use s3db::BackendConfig;
use serde::Deserialize;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

const CONFIG_FILE: ConfigFile = ConfigFile {
    env_var: "GITQUARRY_FEDERATION_CONFIG",
    local_name: "gitquarry-federation.toml",
    global_name: "gitquarry-federation.toml",
};

fn default_gossip_interval_secs() -> u64 {
    300
}

fn default_auto_link_min_sources() -> u32 {
    3
}

fn default_auto_link_min_age_secs() -> u64 {
    24 * 60 * 60
}

fn default_rate_limit_public_max() -> u32 {
    60
}

fn default_rate_limit_window_secs() -> u64 {
    60
}

fn default_rate_limit_token_max() -> u32 {
    120
}

fn default_rate_limit_peer_override_by_ip() -> bool {
    true
}

fn default_sister_reconcile_interval_secs() -> u64 {
    300
}

#[derive(Debug, Deserialize)]
pub struct Config {
    #[serde(flatten)]
    pub backend: BackendConfig,
    pub passphrase: Secret,
    /// What this instance calls itself to others, in gossip and in a sister
    /// handshake: the name they link it under, so it keeps to the rule for a
    /// peer name. Mandatory because there is nothing fit to stand in for it:
    /// the bucket is this server's own business.
    pub instance_name: String,
    pub listen: String,
    /// Lets `listen` and `core_internal_url` be non-loopback addresses. Off by
    /// default: both are guarded by one shared token, so putting them on a
    /// network is a deliberate choice, logged as a warning at startup where
    /// that token would travel over plain HTTP.
    #[serde(default)]
    pub allow_non_loopback: bool,
    /// Core's `internal_bind` with the `/_internal` path.
    pub core_internal_url: String,
    pub internal_token: Secret,
    /// During a rotation, the token `internal_token` replaces: still accepted
    /// on `listen`, never sent to core (`docs/secret-rotation.md`).
    #[serde(default)]
    pub internal_token_previous: Option<Secret>,
    /// `https://<this instance's own public host>` — told to other
    /// instances during gossip so they know how to reach *this* one back.
    /// `None` (the default) means gossip bootstrap/announce-handling is
    /// disabled even if `seed_peers` is set: there's no meaningful
    /// candidate to tell anyone about otherwise.
    #[serde(default)]
    pub own_web_base_url: Option<String>,
    #[serde(default)]
    pub own_git_base_url: Option<String>,
    /// Bootstrap contacts for gossip discovery (section 5) — reached
    /// through *their* own core's public proxy, same as any other peer
    /// call, never loopback. Empty (the default) means no outbound gossip
    /// tick runs at all, though this instance still answers incoming
    /// `/_federation/gossip/announce` from others.
    #[serde(default)]
    pub seed_peers: Vec<String>,
    #[serde(default = "default_gossip_interval_secs")]
    pub gossip_interval_secs: u64,
    #[serde(default = "default_auto_link_min_sources")]
    pub auto_link_min_sources: u32,
    #[serde(default = "default_auto_link_min_age_secs")]
    pub auto_link_min_age_secs: u64,
    /// Requests per window for `/_api/*`/`/_federation/gossip/*` callers
    /// with no (or an invalid) bearer token, keyed by the caller's IP —
    /// see `rate_limit`'s own module doc comment for where that IP
    /// actually comes from through the proxy.
    #[serde(default = "default_rate_limit_public_max")]
    pub rate_limit_public_max: u32,
    #[serde(default = "default_rate_limit_window_secs")]
    pub rate_limit_public_window_secs: u64,
    /// Requests per window for a caller with a valid bearer token, keyed
    /// by the resolved `AccessToken.owner`.
    #[serde(default = "default_rate_limit_token_max")]
    pub rate_limit_token_max: u32,
    #[serde(default = "default_rate_limit_window_secs")]
    pub rate_limit_token_window_secs: u64,
    /// Whether a linked peer's own `rate_limit_override` applies at all to
    /// the public bucket — see `rate_limit`'s module doc comment on why
    /// matching the caller's address against what the peer's URL hosts
    /// resolve to is never a cryptographic guarantee: anyone sharing a throttled/
    /// boosted peer's egress IP gets the same treatment, and that peer can
    /// dodge its own override entirely by calling from a different IP.
    /// Defaults to `true` (keep the heuristic on) — the doc's own closing
    /// section raised this as an open question and this is the answer:
    /// the override is opt-in and moderator-set to begin with (nothing
    /// changes for an instance that never sets one), so the imprecision
    /// only ever affects a peer someone already chose to single out, never
    /// a peer nobody touched. An operator who doesn't want that
    /// collateral-attribution risk at all — even for peers they've
    /// explicitly overridden — can set this to `false` and every public
    /// caller just gets the instance-wide ceiling, no exceptions.
    #[serde(default = "default_rate_limit_peer_override_by_ip")]
    pub rate_limit_peer_override_by_ip: bool,
    /// How often the periodic sister ban-list reconciliation
    /// (`sister::reconcile_with_sister`, section 7 step 2) runs against
    /// every `sister_confirmed` peer — same 300s default as
    /// `gossip_interval_secs`, since both exist to catch what a lost
    /// push/announce missed, not to be a primary delivery path.
    #[serde(default = "default_sister_reconcile_interval_secs")]
    pub sister_reconcile_interval_secs: u64,
    /// Lets peers, gossip candidates and `seed_peers` use plain `http://`,
    /// which carries peer tokens and the sister secret in clear: for a lab or
    /// test setup only, and lets them sit on internal addresses. `false` (the
    /// default) means `https://` only (plus `ssh://` for a git URL), dialed
    /// only at public addresses (`instance_client`).
    #[serde(default)]
    pub allow_insecure_peers: bool,
    /// How long a SIGTERM or SIGINT lets in-flight requests finish before the
    /// process exits (`shutdown_grace_secs`, 1 to 3600, default 120).
    #[serde(rename = "shutdown_grace_secs", default)]
    pub shutdown_grace: Grace,
}

/// The keys [`Config`] reads besides its storage driver's: serde has no list
/// of them, and no `deny_unknown_fields`, for a struct with a flattened field.
const KEYS: &[&str] = &[
    "passphrase",
    "instance_name",
    "listen",
    "allow_non_loopback",
    "core_internal_url",
    "internal_token",
    "internal_token_previous",
    "own_web_base_url",
    "own_git_base_url",
    "seed_peers",
    "gossip_interval_secs",
    "auto_link_min_sources",
    "auto_link_min_age_secs",
    "rate_limit_public_max",
    "rate_limit_public_window_secs",
    "rate_limit_token_max",
    "rate_limit_token_window_secs",
    "rate_limit_peer_override_by_ip",
    "sister_reconcile_interval_secs",
    "allow_insecure_peers",
    "shutdown_grace_secs",
];

/// Stops compiling when [`Config`] gains a field, which [`KEYS`] then needs.
const _: fn(Config) = |Config {
                           backend: _,
                           passphrase: _,
                           instance_name: _,
                           listen: _,
                           allow_non_loopback: _,
                           core_internal_url: _,
                           internal_token: _,
                           internal_token_previous: _,
                           own_web_base_url: _,
                           own_git_base_url: _,
                           seed_peers: _,
                           gossip_interval_secs: _,
                           auto_link_min_sources: _,
                           auto_link_min_age_secs: _,
                           rate_limit_public_max: _,
                           rate_limit_public_window_secs: _,
                           rate_limit_token_max: _,
                           rate_limit_token_window_secs: _,
                           rate_limit_peer_override_by_ip: _,
                           sister_reconcile_interval_secs: _,
                           allow_insecure_peers: _,
                           shutdown_grace: _,
                       }| {};

impl Config {
    /// What this module's listener accepts.
    pub fn accepted_tokens(&self) -> AcceptedTokens {
        AcceptedTokens::new(
            self.internal_token.expose().to_owned(),
            self.internal_token_previous
                .as_ref()
                .map(|previous| previous.expose().to_owned()),
        )
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let config: Config = CONFIG_FILE.load_prepared(path, "see gitquarry-federation.toml.example", |table| {
            let mut unknown = Vec::new();
            gitquarry_config::take_unclaimed_beside_backend(table, "", KEYS, &mut unknown);
            if unknown.is_empty() {
                return Ok(());
            }
            bail!("unknown key in {}: {}", path.display(), unknown.join(", "));
        })?;
        if config.passphrase.expose().trim().is_empty() {
            bail!(
                "{} has no `passphrase` (mandatory: must match gitquarry-core's own bucket passphrase)",
                path.display()
            );
        }
        if config.internal_token.expose().trim().is_empty() {
            bail!(
                "{} has no `internal_token` (mandatory: must match gitquarry-core's [federation].internal_token)",
                path.display()
            );
        }
        if config
            .internal_token_previous
            .as_ref()
            .is_some_and(|previous| previous.expose().trim().is_empty())
        {
            bail!(
                "{} has an empty `internal_token_previous` (remove the key when no rotation is under way)",
                path.display()
            );
        }
        validate_new_peer_name(&config.instance_name)
            .with_context(|| format!("invalid `instance_name` in {}", path.display()))?;
        config.require_loopback_listen(path)?;
        config
            .check_core_internal_url()
            .with_context(|| format!("invalid `core_internal_url` in {}", path.display()))?;
        if config.auto_link_min_sources == 0 {
            bail!(
                "`auto_link_min_sources` = 0 in {} would link any instance nobody vouches for (at least 1)",
                path.display()
            );
        }
        let transport = config.peer_transport();
        if let Some(url) = &config.own_web_base_url {
            validate_web_base_url(url, transport)
                .and_then(|()| require_public_host(url, transport))
                .with_context(|| format!("invalid `own_web_base_url` in {}", path.display()))?;
        }
        if let Some(url) = &config.own_git_base_url {
            validate_git_base_url(url, transport)
                .and_then(|()| require_public_host(url, transport))
                .with_context(|| format!("invalid `own_git_base_url` in {}", path.display()))?;
        }
        for seed in &config.seed_peers {
            validate_web_base_url(seed, transport)
                .with_context(|| format!("invalid `seed_peers` entry in {}", path.display()))?;
        }
        Ok(config)
    }

    fn require_loopback_listen(&self, path: &Path) -> Result<()> {
        let addr: SocketAddr = self
            .listen
            .parse()
            .with_context(|| format!("`listen` in {} is not an ip:port", path.display()))?;
        if addr.ip().is_loopback() {
            return Ok(());
        }
        if !self.allow_non_loopback {
            bail!(
                "`listen` = {} in {} is not a loopback address (use 127.0.0.1 or [::1], \
                 or set `allow_non_loopback = true` to expose it on purpose)",
                self.listen,
                path.display()
            );
        }
        tracing::warn!(
            listen = %self.listen,
            "listen is not loopback: it speaks plain HTTP and requests carry the internal secret, \
             so only expose it on a private network or behind TLS"
        );
        Ok(())
    }

    /// Every call to core carries `internal_token`, and a URL
    /// without `/_internal` gets a 404 from core for each of them.
    fn check_core_internal_url(&self) -> Result<()> {
        let url = reqwest::Url::parse(&self.core_internal_url).context("not a URL")?;
        if !matches!(url.scheme(), "http" | "https") {
            bail!("expected http://, not {}://", url.scheme());
        }
        if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
            bail!("expected only an address and the /_internal path");
        }
        if url.path().trim_end_matches('/') != "/_internal" {
            bail!("its path must be /_internal, as in http://127.0.0.1:8090/_internal");
        }
        if !is_loopback_url(&url) && !self.allow_non_loopback {
            bail!(
                "{} is not loopback (set `allow_non_loopback = true` to reach core over a network on purpose)",
                url.host_str().unwrap_or_default()
            );
        }
        warn_cleartext_url("core_internal_url", &self.core_internal_url);
        Ok(())
    }

    pub fn peer_transport(&self) -> PeerTransport {
        if self.allow_insecure_peers {
            PeerTransport::AllowInsecure
        } else {
            PeerTransport::SecureOnly
        }
    }

    /// Same resolution order as `gitquarry-core`'s own config: explicit env
    /// var > cwd > git repo root > user global.
    pub fn resolve_path() -> Result<PathBuf> {
        CONFIG_FILE.resolve_path()
    }
}
