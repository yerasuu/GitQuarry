//! `gitquarry-artifacts`: loads `gitquarry-artifacts.toml`, bootstraps its
//! own storage backend + cipher against the *same* bucket `gitquarry-core`
//! uses (different code, same passphrase/namespace — see
//! `docs/artifacts-concept.md`'s IPC design decision), and serves its
//! loopback API (`web::run_server`) until shutdown.

use anyhow::{Context, Result};
use gitquarry_artifacts::config::Config;
use gitquarry_artifacts::core_client::CoreClient;
use gitquarry_artifacts::state::ArtifactsState;
use gitquarry_artifacts::web;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    // `RUST_LOG` overrides; otherwise `info`, the same default `gitquarry`
    // and `gitquarry-federation` use, so every process logs alike.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();
    gitquarry_wire::tls::install_crypto_provider();
    if let Err(e) = run().await {
        tracing::error!(target: "gitquarry_artifacts", error = %format!("{e:#}"), "fatal");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let config_path = Config::resolve_path()?;
    let config = Config::load_from(&config_path).with_context(|| format!("loading {}", config_path.display()))?;

    let backend = s3db::build_backend(&config.backend).context("building the storage backend")?;
    let cipher = s3db::bootstrap::get_or_create_cipher(backend.as_ref(), &config.passphrase).await?;

    let core = CoreClient::new(config.core_internal_url.clone(), config.internal_token.clone())?;
    let state = Arc::new(ArtifactsState::new(
        backend,
        Arc::new(cipher),
        core,
        config.limits(),
        config.internal_token,
    ));

    web::run_server(&config.listen, state).await
}
