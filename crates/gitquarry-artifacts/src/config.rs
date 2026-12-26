//! `gitquarry-artifacts.toml`, a separate file from core's `gitquarry.toml`. Its
//! schema and rules are in `gitquarry-config`, which `gitquarry config check`
//! reads too.

pub use gitquarry_config::artifacts::Config;

/// The upload, response and transfer limits of a [`Config`], as
/// [`crate::domain::package::publish_version`], the routes and
/// [`crate::state::ArtifactsState::new`] take them. Built by hand they skip
/// [`Config::load_from`]'s range checks.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_blob_bytes: u64,
    pub quota_bytes: u64,
    pub max_versions_per_package: u64,
    pub max_packument_bytes: u64,
    pub max_concurrent_downloads: u64,
    pub max_concurrent_publishes: u64,
    pub download_idle_timeout_secs: u64,
}

impl Limits {
    /// The layer for a route that buffers its body through axum's `Bytes`,
    /// `Json` or `Form` extractors, which then answer 413 once the body
    /// passes `max_blob_bytes`, before the rest of it is read. It doesn't
    /// reach a body consumed as a stream
    /// ([axum: `DefaultBodyLimit`](https://docs.rs/axum/0.8.9/axum/extract/struct.DefaultBodyLimit.html));
    /// that goes through [`crate::storage::blob::spool`]. A body that
    /// encodes the blob (npm's base64 attachment) is larger than the blob,
    /// and its route has to allow for that.
    pub fn body_limit(&self) -> axum::extract::DefaultBodyLimit {
        axum::extract::DefaultBodyLimit::max(usize::try_from(self.max_blob_bytes).unwrap_or(usize::MAX))
    }
}

impl From<&Config> for Limits {
    fn from(config: &Config) -> Self {
        Limits {
            max_blob_bytes: config.max_blob_bytes,
            quota_bytes: config.quota_bytes,
            max_versions_per_package: config.max_versions_per_package,
            max_packument_bytes: config.max_packument_bytes,
            max_concurrent_downloads: config.max_concurrent_downloads,
            max_concurrent_publishes: config.max_concurrent_publishes,
            download_idle_timeout_secs: config.download_idle_timeout_secs,
        }
    }
}
