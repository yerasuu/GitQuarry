//! `gitquarry-tracker.toml` loading — a separate file from
//! `gitquarry-core`'s own `gitquarry.toml`, same env>cwd>gitroot>userglobal
//! resolution order through `gitquarry-config`, never through
//! `gitquarry-core`'s config module (this crate never depends on that
//! crate at all — same "talks to core only over
//! loopback HTTP" posture `gitquarry-federation` already
//! established).
//!
//! `bucket`/`passphrase` (this instance's own storage, bootstrapped against
//! the *same* bucket `gitquarry-core` uses — different code, same
//! passphrase/namespace), `listen` (this instance's own loopback bind, what
//! core's `[tracker]` section calls `tracker_url`),
//! `core_internal_url`/`internal_token` (reaching core's `/_internal/*`,
//! specifically the `tracker`-scoped instance of it).

use anyhow::{Context, Result, bail};
use gitquarry_config::{ConfigFile, Secret};
use gitquarry_wire::ipc::{AcceptedTokens, warn_cleartext_url};
use gitquarry_wire::shutdown::Grace;
use s3db::BackendConfig;
use serde::Deserialize;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

const CONFIG_FILE: ConfigFile = ConfigFile {
    env_var: "GITQUARRY_TRACKER_CONFIG",
    local_name: "gitquarry-tracker.toml",
    global_name: "gitquarry-tracker.toml",
};

#[derive(Debug, Deserialize)]
pub struct Config {
    #[serde(flatten)]
    pub backend: BackendConfig,
    pub passphrase: Secret,
    pub listen: String,
    /// Lets `listen` be a non-loopback address. Off by default: the listener
    /// speaks plain HTTP behind one bearer token, so exposing it is a
    /// deliberate choice that needs a private network or TLS in front, and is
    /// logged as a warning at startup.
    #[serde(default)]
    pub allow_non_loopback: bool,
    pub core_internal_url: String,
    pub internal_token: Secret,
    /// During a rotation, the token `internal_token` replaces: still accepted
    /// on `listen`, never sent to core (`docs/secret-rotation.md`).
    #[serde(default)]
    pub internal_token_previous: Option<Secret>,
    /// How long a SIGTERM or SIGINT lets in-flight requests finish before the
    /// process exits (`shutdown_grace_secs`, 1 to 3600, default 120).
    #[serde(rename = "shutdown_grace_secs", default)]
    pub shutdown_grace: Grace,
}

/// The keys [`Config`] reads besides its storage driver's: serde has no list
/// of them for a struct with a flattened field.
const KEYS: &[&str] = &[
    "passphrase",
    "listen",
    "allow_non_loopback",
    "core_internal_url",
    "internal_token",
    "internal_token_previous",
    "shutdown_grace_secs",
];

/// Stops compiling when [`Config`] gains a field, which [`KEYS`] then needs.
const _: fn(Config) = |Config {
                           backend: _,
                           passphrase: _,
                           listen: _,
                           allow_non_loopback: _,
                           core_internal_url: _,
                           internal_token: _,
                           internal_token_previous: _,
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

    /// Reads and validates the config in `path`. A key nothing reads doesn't
    /// stop it but is logged as a warning.
    ///
    /// # Errors
    ///
    /// An unreadable or invalid file, or a value out of its rules.
    pub fn load_from(path: &Path) -> Result<Self> {
        let config: Config = CONFIG_FILE.load_prepared(path, "see gitquarry-tracker.toml.example", |table| {
            let mut unknown = Vec::new();
            gitquarry_config::take_unclaimed_beside_backend(table, "", KEYS, &mut unknown);
            gitquarry_config::warn_unknown_keys(path, &unknown);
            Ok(())
        })?;
        if config.passphrase.expose().trim().is_empty() {
            bail!(
                "{} has no `passphrase` (mandatory: must match gitquarry-core's own bucket passphrase)",
                path.display()
            );
        }
        if config.internal_token.expose().trim().is_empty() {
            bail!(
                "{} has no `internal_token` (mandatory: must match gitquarry-core's [tracker].internal_token)",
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
        config.require_loopback_listen(path)?;
        warn_cleartext_url("core_internal_url", &config.core_internal_url);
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

    /// Same resolution order as `gitquarry-core`'s own config: explicit env
    /// var > cwd > git repo root > user global.
    pub fn resolve_path() -> Result<PathBuf> {
        CONFIG_FILE.resolve_path()
    }
}
