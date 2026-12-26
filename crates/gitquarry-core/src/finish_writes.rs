//! hyper drops a request's handler as soon as its client disconnects, at
//! whatever await it is in. A write cut between its effect and its audit entry
//! or event would leave the change with no trace, which anyone could cause by
//! hanging up in time.

use crate::api;
use crate::api::error::ApiError;
use crate::app::AppContext;
use crate::git;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;

/// Runs every request whose method may change data to its end, even if its
/// client leaves. A body that stops half-way is still an error to whoever
/// reads it, so an upload that was cut is refused as before.
///
/// `next` runs in a task of its own: a layer that sets a task-local for the
/// handlers must go inside this one.
pub async fn middleware(State(ctx): State<Arc<AppContext>>, request: Request, next: Next) -> Response {
    if only_reads(&request) {
        return next.run(request).await;
    }
    let for_api = request.uri().path().starts_with(api::PREFIX);
    match ctx.shutdown.run_to_end(next.run(request)).await {
        Ok(response) => response,
        Err(e) if for_api => ApiError::internal(&e).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "request failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}

/// Whether `request` changes nothing. Two `POST`s only read, and are costly
/// enough that whoever stops waiting for one should stop it.
pub fn only_reads(request: &Request) -> bool {
    let path = request.uri().path();
    request.method().is_safe() || git::http::is_fetch(path) || api::is_batch(path)
}
