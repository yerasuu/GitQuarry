//! The public JSON API under `/_api/v1` (decision #144): one prefix, bearer
//! tokens ([`auth`]), one error shape ([`error`]) and opaque cursors
//! ([`cursor`]) shared by every endpoint, so a client learns them once.
//! Every endpoint that changes data takes a [`write::WriteRequest`], and
//! every repo read answers at a [`revision::Revision`]. A resource is
//! addressed by its `uid` and answered in the `resource` envelope.
//!
//! Mounted by `gitquarry_webui::webui::router` on the same port as the web
//! UI and git-smart-HTTP. Everything under the prefix answers JSON, an
//! unknown path or method included, so a client never has to parse an HTML
//! page the UI's catch-all would otherwise render.

mod audit;
pub mod auth;
mod code;
pub mod cursor;
pub mod error;
pub mod idempotency;
pub mod limits;
mod merges;
mod releases;
mod repos;
mod resource;
pub mod revision;
mod token_lifetime;
mod tokens;
mod whoami;
pub mod write;

use crate::app::AppContext;
use axum::Router;
use axum::routing::{any, delete, get, patch, post};
use error::{ApiError, ErrorCode};
use std::sync::Arc;

pub const PREFIX: &str = "/_api/v1";

/// Every `/_api/v1` route, for the caller to merge into its router and
/// give the [`AppContext`] state. `ctx` is the state the caller gives it,
/// which the rate-limit layer ([`limits`]) needs before that happens.
pub fn router(ctx: &Arc<AppContext>) -> Router<Arc<AppContext>> {
    // A per-route fallback, not the merged router's: the web UI sets its own
    // `method_not_allowed_fallback` (a redirect to `/`), which only replaces
    // the routes still on axum's default one.
    Router::new()
        .route("/_api/v1/whoami", get(whoami::handler).fallback(method_not_allowed))
        .route(
            "/_api/v1/repos",
            get(repos::list).post(repos::create).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/repos/{uid}",
            get(repos::view).patch(repos::update).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/repos/{uid}/forks",
            post(repos::fork).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/repos/{uid}/tree",
            get(code::tree).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/repos/{uid}/blob",
            get(code::blob).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/repos/{uid}/commits",
            get(code::commits).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/repos/{uid}/diff",
            get(code::diff).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/repos/{uid}/search",
            get(code::search).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/merges/list/{*repo}",
            get(merges::list).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/merges/view/{*repo}",
            get(merges::view).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/merges/create/{*repo}",
            post(merges::create).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/merges/comment/{*repo}",
            post(merges::comment).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/merges/review/{*repo}",
            post(merges::review).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/merges/edit/{*repo}",
            patch(merges::edit).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/merges/close/{*repo}",
            post(merges::close).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/merges/reopen/{*repo}",
            post(merges::reopen).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/merges/ready/{*repo}",
            post(merges::ready).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/merges/draft/{*repo}",
            post(merges::draft).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/merges/merge/{*repo}",
            post(merges::merge).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/releases/list/{*repo}",
            get(releases::list).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/releases/view/{*repo}",
            get(releases::view).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/releases/create/{*repo}",
            post(releases::create).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/releases/edit/{*repo}",
            patch(releases::edit).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/releases/delete/{*repo}",
            delete(releases::delete).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/releases/assets/upload/{*repo}",
            post(releases::upload).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/releases/assets/download/{*repo}",
            get(releases::download).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/releases/assets/delete/{*repo}",
            delete(releases::delete_asset).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/tokens/self/repos",
            post(tokens::add_repos).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/tokens/self/audit",
            get(audit::list).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/tokens/self",
            delete(token_lifetime::revoke).fallback(method_not_allowed),
        )
        .route(
            "/_api/v1/tokens/self/renew",
            post(token_lifetime::renew).fallback(method_not_allowed),
        )
        .route("/_api/v1/{*rest}", any(not_found))
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(ctx),
            limits::middleware,
        ))
}

async fn not_found() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such endpoint").with_hint("endpoints live under /_api/v1")
}

async fn method_not_allowed() -> ApiError {
    ApiError::new(ErrorCode::MethodNotAllowed, "this endpoint does not take that method")
}
