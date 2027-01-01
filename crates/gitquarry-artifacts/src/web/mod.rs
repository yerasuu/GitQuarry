//! This process's own loopback HTTP server — `listen` in
//! `gitquarry-artifacts.toml` — serving the package routes core's public
//! `/_packages/*` proxy forwards to (`docs/artifacts-concept.md`), plus a
//! health check.
//!
//! # Identity contract with core's proxy
//!
//! Artifacts authenticates nobody itself: it has no sessions, passwords or
//! tokens of its own, and it never reads an `Authorization` header. The
//! proxy in core authenticates the client and forwards the request with:
//!
//! - `X-Internal-Token` (the shared `internal_token`) and the wire version
//!   header, as [`gitquarry_wire::ipc::SignedRequestBuilderExt::signed`]
//!   adds them. [`router`] refuses every request without them (401/409),
//!   comparing the token in constant time, and `caller::Caller` checks the
//!   token again before it reads any identity header, so the headers below
//!   are trusted only on a request that came from core.
//! - [`gitquarry_wire::artifacts::CALLER_HEADER`]: the username core
//!   authenticated, or no header for an anonymous client.
//! - [`gitquarry_wire::artifacts::CALLER_UID_HEADER`]: the uid of that account,
//!   which goes back to core with every question about the caller, since the
//!   name may be another account's by then. A caller without a well-formed one
//!   is a 400.
//! - [`gitquarry_wire::artifacts::CALLER_TOKEN_HEADER`]: the uid of the API
//!   token they used, which goes back to core with every question about the
//!   caller and with the audit trail; no header for a session. A malformed one
//!   is a 400, never a session.
//! - [`gitquarry_wire::artifacts::OWNER_HEADER`]: the namespace the public
//!   URL addresses (`/_packages/<namespace>/...`), resolved by core to
//!   `user:<uid>` or `group:<uid>`. An unknown namespace is core's 404 to
//!   answer; artifacts refuses a missing or malformed value with a 400.
//! - [`gitquarry_wire::artifacts::NAMESPACE_HEADER`]: that namespace's
//!   name, decoded from the URL, validated and re-encoded canonically
//!   (a nested group's `/` as `%2F`). Publish routes refuse a request
//!   without it with a 400, so a proxy that predates it fails closed; reads
//!   don't look at it. An npm publish of `@scope/name` goes through only
//!   when the name is exactly `scope`, unless the package already belongs
//!   to this namespace (`npm::check_scope`, the owner's rule in kb #229).
//! - [`gitquarry_wire::artifacts::NPM_REGISTRY_URL_HEADER`] on npm routes:
//!   the public URL that maps to `/_packages/npm` here, for tarball URLs.
//!
//! The proxy must strip every client-sent copy of those headers (and of
//! `X-Internal-Token`) before setting its own, and must forward the path's
//! percent-encoding untouched: an npm scoped name arrives as
//! `@scope%2fname` and must stay one segment.
//!
//! Every route then asks core, through
//! [`crate::core_client::CoreClient::namespace_permission`], whether the
//! caller holds the tier it needs over that namespace (`caller::READ` to
//! download, `caller::PUBLISH` to publish, `caller::DELETE` to delete); a username is never taken as
//! permission by itself. What a personal access token holds on packages, and in
//! which namespaces, is core's to enforce, before it forwards the request and
//! again in each of those answers: artifacts sees only the identity core
//! settled on.
//!
//! Errors are `{"code", "message", "hint"}` JSON (`error`).

mod caller;
mod error;
mod files;
mod idle_body;
mod npm;
mod raw;
mod removal;

use crate::state::ArtifactsState;
use anyhow::{Context, Result};
use axum::Router;
use axum::routing::{delete, get, put};
use error::ApiError;
use gitquarry_wire::shutdown::{Grace, ModuleShutdown};
use std::sync::Arc;

async fn handler_health() -> &'static str {
    "ok"
}

/// Answers a path no route matches with the JSON error every other failure
/// uses, not axum's empty 404. The usual miss is a scoped npm name written
/// `@scope/name`: the route only matches the slash percent-encoded.
async fn handler_unmatched() -> ApiError {
    ApiError::not_found("no such route").with_hint(
        "scoped npm names must be written @scope%2Fname in the path (npm clients encode the slash themselves)",
    )
}

/// Every route, behind the internal-token check
/// ([`gitquarry_wire::ipc::require_internal_token`]) against
/// `state.accepted_tokens`.
pub fn router(state: Arc<ArtifactsState>) -> Router {
    let accepted = Arc::clone(&state.accepted_tokens);
    Router::new()
        .route("/_internal/health", get(handler_health))
        .route(
            "/_packages/raw/{name}/{version}/{filename}",
            get(raw::handler_get).head(raw::handler_head).put(raw::handler_put),
        )
        .route(
            "/_packages/npm/{name}",
            get(npm::handler_packument).put(npm::handler_publish),
        )
        .route(
            "/_packages/npm/{name}/-/{filename}",
            get(npm::handler_tarball).head(npm::handler_tarball_head),
        )
        .route(
            "/_packages/npm/{name}/-rev/{rev}",
            put(npm::handler_unpublish_version).delete(npm::handler_unpublish_package),
        )
        .route(
            "/_packages/npm/{name}/-/{filename}/-rev/{rev}",
            delete(npm::handler_unpublish_tarball),
        )
        .route("/_internal/packages/{format}/{name}", delete(removal::handler_package))
        .route(
            "/_internal/packages/{format}/{name}/versions/{version}",
            delete(removal::handler_version),
        )
        .fallback(handler_unmatched)
        .with_state(state)
        .layer(axum::middleware::from_fn(move |req, next| {
            let accepted = Arc::clone(&accepted);
            async move { gitquarry_wire::ipc::require_internal_token(&accepted, req, next).await }
        }))
}

/// Serves [`router`] on `bind` until `shutdown` starts draining, then lets
/// open connections finish for up to `grace` ([`ModuleShutdown::serve`]). A
/// download body still streaming holds its connection, so it gets the grace
/// too, whatever `download_idle_timeout_secs` says.
///
/// # Errors
///
/// When `bind` can't be bound, or the server stops with an I/O error.
pub async fn run_server(bind: &str, state: Arc<ArtifactsState>, shutdown: &ModuleShutdown, grace: Grace) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding gitquarry-artifacts's own listener to {bind}"))?;
    shutdown
        .serve(listener, router(state), grace, "gitquarry-artifacts")
        .await
}
