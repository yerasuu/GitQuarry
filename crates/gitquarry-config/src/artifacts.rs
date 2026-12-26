//! `gitquarry-artifacts.toml`: the schema and startup rules of the `gitquarry-artifacts`
//! binary. They live here, and not in its crate, so that `gitquarry config
//! check` holds the file to them without linking the module.
//!
//! `bucket`/`passphrase` are core's own (own prefix, see
//! `docs/artifacts-concept.md`), `listen` is the module's loopback bind, and
//! `core_internal_url`/`internal_token` reach core's `/_internal/*` for
//! permission lookups.

use crate::{ConfigFile, Secret, take_unclaimed_beside_backend, warn_unknown_keys};
use anyhow::{Context, Result, bail};
use gitquarry_wire::ipc::{AcceptedTokens, warn_cleartext_url};
use gitquarry_wire::shutdown::Grace;
use s3db::BackendConfig;
use serde::Deserialize;
use std::net::SocketAddr;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

const CONFIG_FILE: ConfigFile = ConfigFile {
    env_var: "GITQUARRY_ARTIFACTS_CONFIG",
    local_name: "gitquarry-artifacts.toml",
    global_name: "gitquarry-artifacts.toml",
};

/// Largest single blob accepted: 1 MiB to 4 GiB, default 256 MiB.
pub const MAX_BLOB_BYTES_RANGE: RangeInclusive<u64> = (1 << 20)..=(4 << 30);
/// Unique bytes stored for each package owner (see `storage::quota`): 1 MiB
/// to 1 PiB, default 10 GiB.
pub const QUOTA_BYTES_RANGE: RangeInclusive<u64> = (1 << 20)..=(1 << 50);
/// Versions one package may hold (see `storage::package::reserve_version`):
/// 1 to 10000, default 1000. A packument lists every version, each up to
/// `s3db::MAX_OBJECT_BYTES`, so this also bounds what one `GET` of it reads.
pub const MAX_VERSIONS_PER_PACKAGE_RANGE: RangeInclusive<u64> = 1..=10_000;
/// Bytes of one packument response (see `web::npm`): 1 MiB to 4 GiB,
/// default 64 MiB. Building one reads every version record, twice (it is
/// measured before it is sent), so this also bounds what one `GET` reads.
pub const MAX_PACKUMENT_BYTES_RANGE: RangeInclusive<u64> = (1 << 20)..=(4 << 30);
/// Downloads served at once (see `web::files::download_response`): 1 to
/// 1024, default 16. Each holds up to twice `max_blob_bytes` in `TMPDIR`
/// while it decrypts, then the plaintext alone until its client has read it.
pub const MAX_CONCURRENT_DOWNLOADS_RANGE: RangeInclusive<u64> = 1..=1024;
/// Publishes (raw and npm) running at once: 1 to 1024, default 4. Each
/// holds up to twice `max_blob_bytes` in `TMPDIR` (the file and its sealed
/// copy), and an npm one briefly its base64 body beside the decoded tarball.
pub const MAX_CONCURRENT_PUBLISHES_RANGE: RangeInclusive<u64> = 1..=1024;
/// Seconds a download may go without its client taking a chunk: 1 to 3600,
/// default 60.
pub const DOWNLOAD_IDLE_TIMEOUT_SECS_RANGE: RangeInclusive<u64> = 1..=3600;
/// Seconds one call to core's `/_internal/*` may take: 1 to 300, default 10.
pub const CORE_TIMEOUT_SECS_RANGE: RangeInclusive<u64> = 1..=300;
/// Seconds to establish the connection to core: 1 to 60, default 3.
pub const CORE_CONNECT_TIMEOUT_SECS_RANGE: RangeInclusive<u64> = 1..=60;

fn default_max_blob_bytes() -> u64 {
    256 << 20
}

fn default_quota_bytes() -> u64 {
    10 << 30
}

fn default_max_versions_per_package() -> u64 {
    1000
}

fn default_max_packument_bytes() -> u64 {
    64 << 20
}

fn default_max_concurrent_downloads() -> u64 {
    16
}

fn default_max_concurrent_publishes() -> u64 {
    4
}

fn default_download_idle_timeout_secs() -> u64 {
    60
}

fn default_core_timeout_secs() -> u64 {
    10
}

fn default_core_connect_timeout_secs() -> u64 {
    3
}

#[derive(Debug, Deserialize)]
pub struct Config {
    #[serde(flatten)]
    pub backend: BackendConfig,
    pub passphrase: Secret,
    pub listen: String,
    pub core_internal_url: String,
    pub internal_token: Secret,
    /// During a rotation, the token `internal_token` replaces: still accepted
    /// on `listen`, never sent to core (`docs/secret-rotation.md`).
    #[serde(default)]
    pub internal_token_previous: Option<Secret>,
    #[serde(default = "default_max_blob_bytes")]
    pub max_blob_bytes: u64,
    #[serde(default = "default_quota_bytes")]
    pub quota_bytes: u64,
    #[serde(default = "default_max_versions_per_package")]
    pub max_versions_per_package: u64,
    #[serde(default = "default_max_packument_bytes")]
    pub max_packument_bytes: u64,
    #[serde(default = "default_max_concurrent_downloads")]
    pub max_concurrent_downloads: u64,
    #[serde(default = "default_max_concurrent_publishes")]
    pub max_concurrent_publishes: u64,
    #[serde(default = "default_download_idle_timeout_secs")]
    pub download_idle_timeout_secs: u64,
    #[serde(default = "default_core_timeout_secs")]
    pub core_timeout_secs: u64,
    #[serde(default = "default_core_connect_timeout_secs")]
    pub core_connect_timeout_secs: u64,
    /// How long a SIGTERM or SIGINT lets in-flight requests and transfers
    /// finish before the process exits (`shutdown_grace_secs`, 1 to 3600,
    /// default 120).
    #[serde(rename = "shutdown_grace_secs", default)]
    pub shutdown_grace: Grace,
}

/// The keys [`Config`] reads besides its storage driver's: serde has no list
/// of them for a struct with a flattened field.
const KEYS: &[&str] = &[
    "passphrase",
    "listen",
    "core_internal_url",
    "internal_token",
    "internal_token_previous",
    "max_blob_bytes",
    "quota_bytes",
    "max_versions_per_package",
    "max_packument_bytes",
    "max_concurrent_downloads",
    "max_concurrent_publishes",
    "download_idle_timeout_secs",
    "core_timeout_secs",
    "core_connect_timeout_secs",
    "shutdown_grace_secs",
];

/// Stops compiling when [`Config`] gains a field, which [`KEYS`] then needs.
const _: fn(Config) = |Config {
                           backend: _,
                           passphrase: _,
                           listen: _,
                           core_internal_url: _,
                           internal_token: _,
                           internal_token_previous: _,
                           max_blob_bytes: _,
                           quota_bytes: _,
                           max_versions_per_package: _,
                           max_packument_bytes: _,
                           max_concurrent_downloads: _,
                           max_concurrent_publishes: _,
                           download_idle_timeout_secs: _,
                           core_timeout_secs: _,
                           core_connect_timeout_secs: _,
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
        let config: Config = CONFIG_FILE.load_prepared(path, "see gitquarry-artifacts.toml.example", |table| {
            let mut unknown = Vec::new();
            take_unclaimed_beside_backend(table, "", KEYS, &mut unknown);
            warn_unknown_keys(path, &unknown);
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
                "{} has no `internal_token` (mandatory: must match gitquarry-core's [artifacts].internal_token)",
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
        config.check_listen(path)?;
        warn_cleartext_url("core_internal_url", &config.core_internal_url);
        let limits = [
            ("max_blob_bytes", config.max_blob_bytes, &MAX_BLOB_BYTES_RANGE),
            ("quota_bytes", config.quota_bytes, &QUOTA_BYTES_RANGE),
            (
                "max_versions_per_package",
                config.max_versions_per_package,
                &MAX_VERSIONS_PER_PACKAGE_RANGE,
            ),
            (
                "max_packument_bytes",
                config.max_packument_bytes,
                &MAX_PACKUMENT_BYTES_RANGE,
            ),
            (
                "max_concurrent_downloads",
                config.max_concurrent_downloads,
                &MAX_CONCURRENT_DOWNLOADS_RANGE,
            ),
            (
                "max_concurrent_publishes",
                config.max_concurrent_publishes,
                &MAX_CONCURRENT_PUBLISHES_RANGE,
            ),
            (
                "download_idle_timeout_secs",
                config.download_idle_timeout_secs,
                &DOWNLOAD_IDLE_TIMEOUT_SECS_RANGE,
            ),
            ("core_timeout_secs", config.core_timeout_secs, &CORE_TIMEOUT_SECS_RANGE),
            (
                "core_connect_timeout_secs",
                config.core_connect_timeout_secs,
                &CORE_CONNECT_TIMEOUT_SECS_RANGE,
            ),
        ];
        for (key, value, range) in limits {
            if !range.contains(&value) {
                bail!(
                    "{key} = {value} in {} is out of range (use {} to {})",
                    path.display(),
                    range.start(),
                    range.end()
                );
            }
        }
        Ok(config)
    }

    /// The listener has no authentication beyond the shared token, so it must
    /// never be reachable from outside the host: an IP literal in the
    /// loopback range, not a hostname that could resolve elsewhere.
    fn check_listen(&self, path: &Path) -> Result<()> {
        let addr: SocketAddr = self
            .listen
            .parse()
            .with_context(|| format!("`listen` in {} is not an ip:port", path.display()))?;
        if !addr.ip().is_loopback() {
            bail!(
                "`listen` = {} in {} is not a loopback address (use 127.0.0.1 or [::1])",
                self.listen,
                path.display()
            );
        }
        Ok(())
    }

    /// Same resolution order as `gitquarry-core`'s own config: explicit env
    /// var > cwd > git repo root > user global.
    pub fn resolve_path() -> Result<PathBuf> {
        CONFIG_FILE.resolve_path()
    }
}
