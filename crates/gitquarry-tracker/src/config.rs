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

use anyhow::{Result, bail};
use gitquarry_config::{ConfigFile, Secret};
use gitquarry_wire::shutdown::Grace;
use s3db::BackendConfig;
use serde::Deserialize;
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
    pub core_internal_url: String,
    pub internal_token: Secret,
    /// How long a SIGTERM or SIGINT lets in-flight requests finish before the
    /// process exits (`shutdown_grace_secs`, 1 to 3600, default 120).
    #[serde(rename = "shutdown_grace_secs", default)]
    pub shutdown_grace: Grace,
}

impl Config {
    pub fn load_from(path: &Path) -> Result<Self> {
        let config: Config = gitquarry_config::load_toml(path, "see gitquarry-tracker.toml.example")?;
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
        Ok(config)
    }

    /// Same resolution order as `gitquarry-core`'s own config: explicit env
    /// var > cwd > git repo root > user global.
    pub fn resolve_path() -> Result<PathBuf> {
        CONFIG_FILE.resolve_path()
    }
}
