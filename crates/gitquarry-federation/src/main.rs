//! `gitquarry-federation`: loads `gitquarry-federation.toml`, bootstraps
//! its own storage backend + cipher against the *same* bucket
//! `gitquarry-core` uses (different code, same passphrase/namespace — see
//! `docs/federation-binary-split-concept.md` section 4), and serves its
//! loopback API (`web::run_server`) until shutdown.

#[cfg(not(target_os = "linux"))]
compile_error!(
    "gitquarry-federation runs on Linux only; of this workspace, only gq (package gitquarry-cli) builds elsewhere"
);

use anyhow::{Context, Result};
use gitquarry_federation::config::Config;
use gitquarry_federation::core_client::CoreClient;
use gitquarry_federation::gossip::{self, GossipCandidateWire, GossipTable};
use gitquarry_federation::rate_limit::PeerRateLimiter;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::{PeerTransport, require_same_host, require_usable_peer};
use gitquarry_federation::web;
use gitquarry_wire::shutdown::ModuleShutdown;
use gitquarry_wire::without_contents;
use std::sync::Arc;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let usage = "usage: gitquarry-federation [--config PATH] [--set KEY=VALUE]...\n\nLoopback module of gitquarry; reads gitquarry-federation.toml.";
    match gitquarry_config::module_args(
        "GITQUARRY_FEDERATION_CONFIG",
        "gitquarry-federation",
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
    // `RUST_LOG` overrides; otherwise `info`, same default `gitquarry`
    // itself uses, so both processes log at the same level out of the box.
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
            tracing::error!(target: "gitquarry_federation", error = %without_contents(&e), "fatal");
            std::process::exit(1);
        }
    }
}

async fn run() -> Result<()> {
    let config_path = Config::resolve_path()?;
    let config = Config::load_from(&config_path).with_context(|| format!("loading {}", config_path.display()))?;

    let shutdown = ModuleShutdown::install()?;

    let peer_transport = config.peer_transport();
    if peer_transport == PeerTransport::AllowInsecure {
        tracing::warn!(
            target: "gitquarry_federation",
            "allow_insecure_peers = true: peers may use http://, which sends peer tokens and the sister secret \
             in clear, and internal addresses; meant for a lab or test setup only"
        );
    }

    let backend = gitquarry_config::open_bucket(&config.backend)?;
    let bootstrap = gitquarry_config::open_module_cipher(backend.as_ref(), config.passphrase.expose());
    let Some(cipher) = shutdown.unless_draining(bootstrap).await? else {
        return Ok(());
    };

    let self_announce = match (&config.own_web_base_url, &config.own_git_base_url) {
        (Some(web), Some(git)) => {
            if require_same_host(web, git).is_err() {
                tracing::warn!(
                    target: "gitquarry_federation",
                    own_web_base_url = %web,
                    own_git_base_url = %git,
                    "own_git_base_url is not on the host of own_web_base_url: other instances drop this one from \
                     gossip, so only a manual link reaches it"
                );
            }
            Some(GossipCandidateWire {
                name: config.instance_name.clone(),
                web_base_url: web.clone(),
                git_base_url: git.clone(),
            })
        }
        _ => {
            if !config.seed_peers.is_empty() {
                tracing::warn!(
                    target: "gitquarry_federation",
                    "seed_peers is set but own_web_base_url/own_git_base_url aren't both configured — this \
                     instance will answer gossip but never initiate it"
                );
            }
            None
        }
    };

    let state = Arc::new(FederationState {
        backend,
        cipher: Arc::new(cipher),
        core: CoreClient::new(
            config.core_internal_url.clone(),
            config.internal_token.expose().to_owned(),
        )?,
        gossip: Arc::new(GossipTable::default()),
        self_announce,
        rate_limiter: Arc::new(PeerRateLimiter::default()),
        rate_limit_public_max: config.rate_limit_public_max,
        rate_limit_public_window: Duration::from_secs(config.rate_limit_public_window_secs),
        rate_limit_token_max: config.rate_limit_token_max,
        rate_limit_token_window: Duration::from_secs(config.rate_limit_token_window_secs),
        rate_limit_peer_override_by_ip: config.rate_limit_peer_override_by_ip,
        peer_overrides: Default::default(),
        peer_transport,
        peer_repos: Default::default(),
    });
    let check = async {
        check_stored_peers(&state).await;
        Ok(())
    };
    if shutdown.unless_draining(check).await?.is_none() {
        return Ok(());
    }

    // Seeds are other instances: the listener must not wait on them, and the
    // first tick still comes after the bootstrap it builds on.
    let seed_peers = config.seed_peers.clone();
    let (tick_shutdown, tick_state) = (shutdown.clone(), Arc::clone(&state));
    let (interval, min_sources, min_age) = (
        config.gossip_interval_secs,
        config.auto_link_min_sources,
        config.auto_link_min_age_secs,
    );
    shutdown.spawn(async move {
        if let Some(self_info) = &tick_state.self_announce {
            let (backend, cipher) = (tick_state.backend.as_ref(), tick_state.cipher.as_ref());
            if let Err(e) = tick_state.gossip.refresh_bans(backend, cipher, peer_transport).await {
                tracing::warn!(target: "gitquarry_federation", error = %without_contents(&e), "couldn't read the bans before contacting the seeds; the first gossip tick drops what is banned");
            }
            // The bootstrap only fills the in-memory gossip table, so a drain
            // drops it rather than wait for seeds that may never answer.
            let failed = tokio::select! {
                () = tick_shutdown.draining() => return,
                failed = gossip::bootstrap_seeds(&tick_state.gossip, &seed_peers, self_info, peer_transport) => failed,
            };
            // On its own, so the ticks don't wait hours for a seed that is down.
            tick_shutdown.spawn(gossip::retry_seeds(
                tick_shutdown.clone(),
                Arc::clone(&tick_state),
                failed,
                gossip::SEED_RETRY_DELAY,
            ));
        }
        gossip::run_periodic_tick(tick_shutdown, tick_state, interval, min_sources, min_age).await;
    });
    shutdown.spawn(gitquarry_federation::sister::run_periodic_reconcile_tick(
        shutdown.clone(),
        Arc::clone(&state),
        config.sister_reconcile_interval_secs,
    ));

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

/// Peers stored before `http://` (or while the opt-in was on) or credentials in
/// a URL were refused are kept as they are and refused at call time
/// (`validate::require_usable_peer`); this names them once at startup so
/// the operator sees what stopped working. Links to an instance that has
/// another are named too, since each has an access level of its own.
///
/// Also puts right which instances are noted as not banned before the first
/// request asks, as the bucket may have been restored, or written by an earlier
/// version, since the last run. Never fatal.
async fn check_stored_peers(state: &FederationState) {
    let peers = match gitquarry_federation::access::list_all_peers(state.backend.as_ref(), &state.cipher).await {
        Ok(peers) => peers,
        Err(e) => {
            tracing::warn!(target: "gitquarry_federation", error = %without_contents(&e), "couldn't list peers to check them");
            return;
        }
    };
    gitquarry_federation::access::align_instance_bans(state.backend.as_ref(), &state.cipher, &peers).await;
    for peer in peers.iter().filter(|p| !p.banned) {
        if let Err(e) = require_usable_peer(&peer.web_base_url, &peer.git_base_url, state.peer_transport) {
            tracing::warn!(target: "gitquarry_federation", peer = %peer.name, error = %without_contents(&e), "stored peer is refused: no call or credential goes to that URL");
        }
    }
    for peer in &peers {
        for other in gitquarry_federation::access::other_links(&peers, peer) {
            tracing::warn!(target: "gitquarry_federation", peer = %peer.name, other = %other.name, "one instance is linked under two names, each with its own access level: delete one on /_peers");
        }
    }
}
