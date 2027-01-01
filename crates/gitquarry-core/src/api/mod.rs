//! The public JSON API under `/_api/v1` (decision #144): one prefix, bearer
//! tokens ([`auth`]), one error shape ([`error`]) and opaque cursors
//! ([`cursor`]) shared by every endpoint, so a client learns them once.
//! Every endpoint that changes data takes a [`write::WriteRequest`], and
//! every repo read answers at a [`revision::Revision`]. A resource is
//! addressed by its `uid` and answered in the `resource` envelope. Every
//! route is one entry of the table in [`routes`], which `GET /_api/v1` and
//! the OpenAPI document at `GET /_api/v1/openapi.json` describe.
//! `POST /_api/v1/batch` ([`batch`]) runs several of its reads in one
//! request, each as the request of its own it stands for.
//!
//! Mounted by `gitquarry_webui::webui::router` on the same port as the web
//! UI and git-smart-HTTP. Everything under the prefix answers JSON, an
//! unknown path or method included, so a client never has to parse an HTML
//! page the UI's catch-all would otherwise render.

mod account;
mod audit;
pub mod auth;
mod batch;
mod code;
pub mod cursor;
pub mod error;
pub mod idempotency;
mod instance_audit;
mod landing;
pub mod limits;
mod merges;
pub(crate) mod packages;
mod refs;
mod releases;
mod repos;
mod resource;
pub mod revision;
mod routes;
mod search;
mod token_grant;
mod token_lifetime;
mod token_version;
mod tokens;
mod tracker;
mod whoami;
pub mod write;

use crate::app::AppContext;
use crate::client_url;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::any;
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
    routes::routes()
        .into_iter()
        .fold(Router::new(), |router, route| {
            let path = format!("{PREFIX}{}", route.path);
            router.route(&path, route.methods(ctx).fallback(method_not_allowed))
        })
        .route("/_api/v1/{*rest}", any(not_found))
        .layer(axum::middleware::from_fn_with_state(Arc::clone(ctx), settle_links))
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(ctx),
            limits::middleware,
        ))
        .layer(axum::middleware::from_fn(forbid_storing))
}

/// Keeps every answer out of any cache: each is for one token, and may hold
/// what only it is shown, a confidential issue among it. An `ETag` still works
/// for a client that keeps its own copy.
async fn forbid_storing(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

/// Settles the address that the links of an answer start with before any
/// handler builds one from the request's headers. The reads of a batch get
/// the batch's, already settled.
async fn settle_links(State(ctx): State<Arc<AppContext>>, mut request: Request, next: Next) -> Response {
    let uri = request.uri().clone();
    client_url::settle_host(request.headers_mut(), &uri);
    match client_url::settle_scheme(&ctx, request.headers_mut()).await {
        Ok(()) => next.run(request).await,
        Err(e) => ApiError::internal(&e).into_response(),
    }
}

/// Whether `path` is the batch's, which runs only reads.
pub(crate) fn is_batch(path: &str) -> bool {
    path.strip_prefix(PREFIX) == Some(batch::PATH)
}

async fn not_found() -> ApiError {
    no_such_endpoint()
}

async fn method_not_allowed() -> ApiError {
    wrong_method()
}

fn no_such_endpoint() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such endpoint")
        .with_hint("`GET /_api/v1` lists every endpoint, `GET /_api/v1/openapi.json` describes them")
}

fn wrong_method() -> ApiError {
    ApiError::new(ErrorCode::MethodNotAllowed, "this endpoint does not take that method")
}
