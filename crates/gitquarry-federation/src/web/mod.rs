//! This process's own loopback HTTP server — `listen` in
//! `gitquarry-federation.toml`. Every route here is reached exactly one
//! way: through `gitquarry-core`'s proxy (`docs/federation-binary-split-concept.md`
//! section 3A/3C), which is itself the only thing that ever calls this
//! bind address. Accordingly the *whole* router (not a subset) requires
//! the shared `X-Internal-Token` secret — "ambos lados protegen las
//! llamadas loopback con el secreto compartido" is section 3's own
//! framing, and core is the only legitimate caller of any route here,
//! public-API-shaped or not.

use gitquarry_wire::ipc::AcceptedTokens;
use gitquarry_wire::shutdown::{Grace, ModuleShutdown};

mod api;
mod api_pulls;
mod gossip;
mod internal_out;
mod peers;
mod remote_pulls;
pub mod session;
mod sister;
mod tokens;

mod rate_limit_middleware;

use crate::state::FederationState;
use anyhow::{Context, Result};
use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderValue, header};
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::get;
use std::sync::Arc;

/// `/_api/*` and `/_federation/gossip/*` — genuinely externally-reached
/// (via core's proxy, or peer-to-peer for gossip), so this is the one
/// group `rate_limit_middleware` actually protects (section 6). Split from
/// [`other_routes`] so the rate-limit layer applies to exactly this
/// surface, not to the session-gated or `/_internal-out/*` groups, which
/// have their own gates and are never hit by an arbitrary caller.
fn public_routes(state: Arc<FederationState>) -> Router {
    Router::new()
        .route("/_api/instance", get(api::handler_instance_get))
        .route("/_api/repos", get(api::handler_repos_get))
        .route("/_api/repos/{*name}", get(api::handler_repo_get))
        .route(
            "/_api/pulls",
            get(api_pulls::handler_list_get).post(api_pulls::handler_create_post),
        )
        .route("/_api/pulls/detail", get(api_pulls::handler_detail_get))
        .route(
            "/_api/pulls/comment",
            axum::routing::post(api_pulls::handler_comment_post),
        )
        .route("/_api/pulls/merge", axum::routing::post(api_pulls::handler_merge_post))
        .route("/_api/banned-peers", get(api::handler_banned_peers_get))
        .route(
            "/_federation/gossip/announce",
            axum::routing::post(gossip::handler_announce),
        )
        .route("/_federation/gossip/peers", get(gossip::handler_peers))
        .route(
            "/_federation/sister/handshake",
            axum::routing::post(sister::handler_handshake_post),
        )
        .route(
            "/_federation/sister/verify",
            axum::routing::post(sister::handler_verify_post),
        )
        .route(
            "/_federation/sister/ban-event",
            axum::routing::post(sister::handler_ban_event_post),
        )
        .route("/_federation/sister/bans", get(sister::handler_bans_get))
        .route("/_federation/sister/end", axum::routing::post(sister::handler_end_post))
        .layer(axum::middleware::from_fn(rate_limit_middleware::layer(Arc::clone(
            &state,
        ))))
        .layer(axum::middleware::from_fn(cache_by_credential))
        .with_state(state)
}

/// The same URL answers a bearer token with more than it answers everyone, so
/// a cache in front must not hand one caller's answer to another, nor keep a
/// token's at all.
async fn cache_by_credential(req: Request, next: Next) -> Response {
    let credentialed = req.headers().contains_key(header::AUTHORIZATION);
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.append(header::VARY, HeaderValue::from_static("Authorization"));
    if credentialed {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    resp
}

/// Core's readiness probe (`gitquarry_core::readiness`): an answer at all
/// proves this process is up, holds core's `internal_token` and speaks
/// core's wire version, since [`run_server`]'s token layer answers 401 or
/// 409 before this is reached. Same route and body as the tracker's and
/// artifacts' own.
async fn handler_health() -> &'static str {
    "ok"
}

fn other_routes(state: Arc<FederationState>) -> Router {
    Router::new()
        .route("/_internal/health", get(handler_health))
        .route("/_peers", get(peers::handler_peers_get).post(peers::handler_peers_post))
        .route(
            "/_remote_pulls/comment",
            axum::routing::post(remote_pulls::handler_comment_post),
        )
        .route(
            "/_remote_pulls/create",
            axum::routing::post(remote_pulls::handler_create_post),
        )
        .route(
            "/_account/tokens",
            get(tokens::handler_tokens_get).post(tokens::handler_tokens_post),
        )
        .route("/_internal-out/peer/{name}", get(internal_out::handler_peer_lookup))
        .route("/_internal-out/peers", get(internal_out::handler_peers_list))
        .route("/_internal-out/peer-repos", get(internal_out::handler_peer_repos))
        .route(
            "/_internal-out/credential/{peer_name}",
            get(internal_out::handler_credential_lookup),
        )
        .route(
            "/_internal-out/fork",
            axum::routing::post(internal_out::handler_fork_post),
        )
        .route(
            "/_internal-out/tokens/resolve",
            axum::routing::post(internal_out::handler_tokens_resolve_post),
        )
        .route(
            "/_internal-out/tokens/revoke-owner",
            axum::routing::post(internal_out::handler_tokens_revoke_owner_post),
        )
        .with_state(state)
}

pub fn router(state: Arc<FederationState>) -> Router {
    public_routes(Arc::clone(&state)).merge(other_routes(state))
}

/// Serves [`router`] on `bind` behind the internal-token check until
/// `shutdown` starts draining, then lets open connections finish for up to
/// `grace` ([`ModuleShutdown::serve`]).
///
/// # Errors
///
/// When `bind` can't be bound, or the server stops with an I/O error.
pub async fn run_server(
    bind: &str,
    state: Arc<FederationState>,
    accepted: AcceptedTokens,
    shutdown: &ModuleShutdown,
    grace: Grace,
) -> Result<()> {
    let accepted = Arc::new(accepted);
    let app = router(state).layer(axum::middleware::from_fn(move |req, next| {
        let accepted = Arc::clone(&accepted);
        async move { gitquarry_wire::ipc::require_internal_token(&accepted, req, next).await }
    }));
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding gitquarry-federation's own listener to {bind}"))?;
    shutdown.serve(listener, app, grace, "gitquarry-federation").await
}
