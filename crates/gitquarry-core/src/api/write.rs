//! What every `/_api/v1` endpoint that changes data takes (decision #144),
//! so `dry_run` and `Idempotency-Key` ([`super::idempotency`]) mean the
//! same thing on all of them.
//!
//! A write handler takes a [`WriteRequest`] as its last extractor (it reads
//! the body) and does its work inside [`WriteRequest::run`], branching on
//! the [`Mode`] it is handed. In [`Mode::DryRun`] the handler validates
//! everything it would validate for real, checks permissions the same way,
//! and answers with what it would do, but writes nothing: no bucket object,
//! no git ref, no event. A dry run never reads or writes an idempotency
//! key either, so it neither replays a stored answer nor takes the key.

use super::auth::ApiPrincipal;
use super::error::{ApiError, ErrorCode};
use super::idempotency;
use crate::app::AppContext;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{FromRequest, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{Method, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::de::DeserializeOwned;
use std::future::Future;
use std::sync::Arc;

/// Whether a write happens or is only described.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Apply,
    /// `?dry_run=true`: validate and describe, write nothing.
    DryRun,
}

/// `?dry_run=`, read at the edge: only `true` and `false`, so a typo such as
/// `dry_run=ture` is refused instead of quietly running the write for real.
fn mode(query: Option<&str>) -> Result<Mode, ApiError> {
    let mut mode = Mode::Apply;
    for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        if key == "dry_run" {
            mode = match value.as_ref() {
                "true" => Mode::DryRun,
                "false" => Mode::Apply,
                _ => {
                    return Err(
                        ApiError::new(ErrorCode::InvalidParameter, "`dry_run` must be `true` or `false`")
                            .with_hint("omit it to apply the change"),
                    );
                }
            };
        }
    }
    Ok(mode)
}

#[derive(Debug)]
struct Idempotent {
    key: String,
    fingerprint: String,
}

/// One write request: its [`Mode`], its `Idempotency-Key` if it sent one,
/// and its raw body, which the handler parses itself inside [`Self::run`].
#[derive(Debug)]
pub struct WriteRequest {
    mode: Mode,
    idempotent: Option<Idempotent>,
    body: Bytes,
}

impl WriteRequest {
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Runs the write `op` in this request's [`Mode`] and answers with what
    /// it returns. With an `Idempotency-Key`, `principal`'s token and the key
    /// decide whether `op` runs at all or a stored answer is replayed, as
    /// [`super::idempotency`] describes; `principal` must be the one the
    /// handler authorized the write for.
    pub async fn run<F, Fut>(self, ctx: &AppContext, principal: &ApiPrincipal, op: F) -> Response
    where
        F: FnOnce(Mode, Bytes) -> Fut,
        Fut: Future<Output = Result<Response, ApiError>>,
    {
        match (self.mode, self.idempotent) {
            (Mode::Apply, Some(idempotent)) => {
                let write = op(Mode::Apply, self.body);
                idempotency::run(
                    ctx,
                    &principal.token().uid,
                    &idempotent.key,
                    &idempotent.fingerprint,
                    write,
                )
                .await
            }
            (mode, _) => op(mode, self.body).await.unwrap_or_else(IntoResponse::into_response),
        }
    }
}

/// A JSON object body, unknown fields refused so a misspelt one is an
/// error instead of a setting silently left alone. An empty body is `{}`.
///
/// # Errors
///
/// `invalid_parameter` for a body that isn't such an object.
pub fn parse<T: DeserializeOwned>(body: &Bytes) -> Result<T, ApiError> {
    let body: &[u8] = if body.is_empty() { b"{}" } else { body };
    serde_json::from_slice(body).map_err(|e| {
        ApiError::new(ErrorCode::InvalidParameter, format!("invalid request body: {e}"))
            .with_hint("send a JSON object with only the documented fields")
    })
}

/// The body, read under axum's `DefaultBodyLimit`, the same cap every other
/// body extractor on the router has.
async fn read_body<S: Send + Sync>(request: Request, state: &S) -> Result<Bytes, ApiError> {
    Bytes::from_request(request, state).await.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(ErrorCode::RequestTooLarge, "the request body is too large")
        } else {
            ApiError::new(ErrorCode::InvalidParameter, "the request body could not be read")
        }
    })
}

/// Holds a write back until its body is in, so that its handler decides by
/// what is stored then: the token, the account and the grants of when the
/// request began may be long gone, as the sender takes as long as it likes.
/// Only a request with a valid token gets its body read.
///
/// Not for a [`StreamedWrite`], whose handler reads the body and has to check
/// again after it.
pub(super) async fn after_body(State(ctx): State<Arc<AppContext>>, request: Request, next: Next) -> Response {
    match with_body(&ctx, request).await {
        Ok(request) => next.run(request).await,
        Err(refusal) => refusal.into_response(),
    }
}

async fn with_body(ctx: &Arc<AppContext>, request: Request) -> Result<Request, ApiError> {
    // Nothing to wait for: the handler authenticates it, once.
    if request.body().is_end_stream() {
        return Ok(request);
    }
    let (mut parts, body) = request.into_parts();
    let principal = ApiPrincipal::from_request_parts(&mut parts, ctx).await?;
    let body = read_body(Request::from_parts(parts.clone(), body), ctx).await?;
    parts.extensions.insert(principal.admitted());
    Ok(Request::from_parts(parts, Body::from(body)))
}

impl<S: Send + Sync> FromRequest<S> for WriteRequest {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let mode = mode(request.uri().query())?;
        let key = request
            .headers()
            .get(idempotency::HEADER)
            .map(idempotency::parse_key)
            .transpose()?;
        let method = request.method().clone();
        let uri = request.uri().clone();
        let body = read_body(request, state).await?;
        let idempotent = key.map(|key| Idempotent {
            fingerprint: idempotency::fingerprint(&method, &uri, &body),
            key,
        });
        Ok(WriteRequest { mode, idempotent, body })
    }
}

/// A write whose body is not JSON but a file the handler streams to disk
/// itself (a release asset), so it is never held in memory whole. `dry_run`
/// and `Idempotency-Key` mean what they mean on a [`WriteRequest`]; the
/// key's fingerprint takes the body's SHA-256 where a [`WriteRequest`]'s
/// takes the body.
#[derive(Debug)]
pub struct StreamedWrite {
    mode: Mode,
    key: Option<String>,
    method: Method,
    uri: Uri,
}

impl StreamedWrite {
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Whether [`Self::run`] goes through an `Idempotency-Key`, and so may
    /// answer a retry with the first request's stored answer.
    pub fn keyed(&self) -> bool {
        self.mode == Mode::Apply && self.key.is_some()
    }

    /// Runs `op` as [`WriteRequest::run`] does. `body_sha256` is the hash of
    /// the body the handler has read; a dry run has read none and passes
    /// anything, since it never takes the key.
    pub async fn run<F, Fut>(self, ctx: &AppContext, principal: &ApiPrincipal, body_sha256: &str, op: F) -> Response
    where
        F: FnOnce(Mode) -> Fut,
        Fut: Future<Output = Result<Response, ApiError>>,
    {
        match (self.mode, self.key) {
            (Mode::Apply, Some(key)) => {
                let fingerprint = idempotency::fingerprint(&self.method, &self.uri, body_sha256.as_bytes());
                idempotency::run(ctx, &principal.token().uid, &key, &fingerprint, op(Mode::Apply)).await
            }
            (mode, _) => op(mode).await.unwrap_or_else(IntoResponse::into_response),
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for StreamedWrite {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(StreamedWrite {
            mode: mode(parts.uri.query())?,
            key: parts
                .headers
                .get(idempotency::HEADER)
                .map(idempotency::parse_key)
                .transpose()?,
            method: parts.method.clone(),
            uri: parts.uri.clone(),
        })
    }
}
