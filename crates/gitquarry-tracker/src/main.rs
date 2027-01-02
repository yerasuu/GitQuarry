//! `gitquarry-tracker`: loads `gitquarry-tracker.toml`, bootstraps its own
//! storage backend + cipher against the *same* bucket `gitquarry-core` uses
//! (different code, same passphrase/namespace — see
//! `docs/tracker-binary-split-concept.md`'s IPC design decision), and serves
//! its loopback API (`web::run_server`) until shutdown.

#[cfg(not(target_os = "linux"))]
compile_error!(
    "gitquarry-tracker runs on Linux only; of this workspace, only gq (package gitquarry-cli) builds elsewhere"
);

use anyhow::{Context, Result};
use gitquarry_tracker::config::Config;
use gitquarry_tracker::core_client::CoreClient;
use gitquarry_tracker::state::TrackerState;
use gitquarry_tracker::web;
use gitquarry_wire::shutdown::ModuleShutdown;
use gitquarry_wire::without_contents;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let usage = "usage: gitquarry-tracker [--config PATH] [--set KEY=VALUE]...\n\nLoopback module of gitquarry; reads gitquarry-tracker.toml.";
    match gitquarry_config::module_args(
        "GITQUARRY_TRACKER_CONFIG",
        "gitquarry-tracker",
        env!("CARGO_PKG_VERSION"),
        usage,
    ) {
        Ok(true) => {}
        Ok(false) => return,
        Err(e) => {
            // stderr, not tracing: no subscriber yet, and this is the whole diagnostic of a usage error
            eprintln!("{e:#}");
            std::process::exit(2);
        }
    }
    // `RUST_LOG` overrides; otherwise `info`, the same default `gitquarry`
    // and `gitquarry-federation` use, so every process logs alike.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        // With nobody left to read stderr, reporting a failed write there panics
        // whatever task was logging, the one that handles SIGTERM included.
        .log_internal_errors(false)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();
    gitquarry_wire::tls::install_crypto_provider();
    match run().await {
        // Past the grace the drain leaves work running; exiting here, not returning from
        // `main`, keeps the runtime from waiting on it (blocking tasks are waited for on drop).
        Ok(()) => std::process::exit(0),
        Err(e) => {
            tracing::error!(target: "gitquarry_tracker", error = %without_contents(&e), "fatal");
            std::process::exit(1);
        }
    }
}

async fn run() -> Result<()> {
    let config_path = Config::resolve_path()?;
    let config = Config::load_from(&config_path).with_context(|| format!("loading {}", config_path.display()))?;

    let shutdown = ModuleShutdown::install()?;

    let backend = gitquarry_config::open_bucket(&config.backend)?;
    let bootstrap = gitquarry_config::open_module_cipher(backend.as_ref(), config.passphrase.expose());
    let Some(cipher) = shutdown.unless_draining(bootstrap).await? else {
        return Ok(());
    };

    let state = Arc::new(TrackerState {
        backend,
        cipher: Arc::new(cipher),
        core: CoreClient::new(
            config.core_internal_url.clone(),
            config.internal_token.expose().to_owned(),
        )?,
        background: shutdown.clone(),
    });

    tokio::spawn(gitquarry_wire::ipc::report_wire_mismatch(
        "gitquarry",
        format!("{}/health", config.core_internal_url.trim_end_matches('/')),
        config.internal_token.expose().to_owned(),
    ));

    web::run_server(
        &config.listen,
        state,
        config.accepted_tokens(),
        &shutdown,
        config.shutdown_grace,
    )
    .await
}
