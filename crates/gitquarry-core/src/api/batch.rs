//! `POST /_api/v1/batch` (kb #437): several reads in one request, so an
//! agent fetches a tree, a few files and a merge request in one round trip.
//!
//! Each read is a `GET` path under the prefix, dispatched in order through
//! the API's own router as a request of its own, with the batch's principal
//! ([`super::auth::Delegated`]) standing in for its credential: every
//! extractor, scope, ceiling, path list, revision and rate limit applies to
//! it as to that `GET`, so its entry holds what the `GET` would have
//! answered the same token. A path is matched against the route table
//! ([`routes::target`]) before it is dispatched, and only reaches a handler
//! when it names a JSON `GET` with no query parameter its route doesn't
//! document; anything else gets its own error entry. A failing read never
//! fails the batch.
//!
//! Every read is charged to the token's rate on top of the batch itself
//! ([`super::limits`]). The whole answer is held to `[api]
//! max_response_bytes` as any answer is: an entry that would take it past
//! that is answered `response_too_large` instead, never cut.

use super::auth::ApiPrincipal;
use super::error::{ApiError, ErrorCode};
use super::routes::{self, Route, Target};
use super::{PREFIX, limits, write};
use crate::app::AppContext;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Request, State};
use axum::handler::Handler;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::MethodRouter;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::error;

/// The batch's own path under [`PREFIX`].
pub(super) const PATH: &str = "/batch";
pub const MAX_REQUESTS: usize = 20;
pub const MAX_BODY_BYTES: usize = 64 * 1024;
pub const MAX_ID_BYTES: usize = 64;
pub const MAX_PATH_BYTES: usize = 2048;

/// The batch's headers a read is given: those resource URLs and the
/// failed-credential limit are built from, as its own request would carry.
const FORWARDED: [&str; 3] = ["host", "x-forwarded-proto", "x-forwarded-for"];

/// The headers of a read's answer its entry keeps; the rest describe the
/// transport, which is the batch's.
const KEPT: [&str; 7] = [
    "etag",
    "location",
    "retry-after",
    "ratelimit-limit",
    "ratelimit-remaining",
    "ratelimit-reset",
    "ratelimit-policy",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchRequest {
    requests: Vec<Read>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    id: String,
    path: String,
}

#[derive(Serialize)]
struct Entry<'a> {
    id: &'a str,
    status: u16,
    headers: BTreeMap<&'static str, &'a str>,
    body: Value,
}

pub(super) async fn handler(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    request: Request,
) -> Result<Response, ApiError> {
    if request.uri().query().is_some() {
        return Err(
            ApiError::new(ErrorCode::InvalidParameter, "the batch takes no query parameters")
                .with_hint("put each read's own parameters in its `path`"),
        );
    }
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, MAX_BODY_BYTES).await.map_err(|e| {
        if limits::over_limit(&e) {
            ApiError::new(ErrorCode::RequestTooLarge, "the batch is larger than 64 KiB")
        } else {
            ApiError::new(ErrorCode::InvalidParameter, "the request body could not be read")
        }
    })?;
    let reads = checked(write::parse::<BatchRequest>(&body)?.requests)?;
    let table = routes::routes();
    let dispatch = MethodRouter::new().fallback_service(super::router(&ctx).with_state(Arc::clone(&ctx)));
    let cap = ctx.api_limits.max_response_bytes();
    let fallbacks: Vec<Vec<u8>> = reads.iter().map(|read| too_large(&read.id)).collect();
    // What the entries not yet answered need at least: each can always
    // shrink to its `response_too_large`, so that much stays free.
    let mut reserved: usize = fallbacks.iter().map(Vec::len).sum();
    let mut used = OPEN.len() + CLOSE.len() + reads.len().saturating_sub(1);
    let mut entries = Vec::with_capacity(reads.len());
    for (read, fallback) in reads.iter().zip(fallbacks) {
        reserved -= fallback.len();
        let response = match target(&table, &read.path) {
            Ok(uri) => {
                let request = sub_request(&parts, &principal, uri);
                Handler::call(dispatch.clone(), request, ()).await
            }
            Err(e) => e.into_response(),
        };
        let entry = entry(&read.id, response, cap).await;
        let entry = if used + entry.len() + reserved <= cap {
            entry
        } else {
            fallback
        };
        used += entry.len();
        entries.push(entry);
    }
    Ok(answer(&entries))
}

const OPEN: &[u8] = br#"{"responses":["#;
const CLOSE: &[u8] = b"]}";

fn answer(entries: &[Vec<u8>]) -> Response {
    let mut body = Vec::with_capacity(OPEN.len() + CLOSE.len() + entries.iter().map(|e| e.len() + 1).sum::<usize>());
    body.extend_from_slice(OPEN);
    for (i, entry) in entries.iter().enumerate() {
        if i > 0 {
            body.push(b',');
        }
        body.extend_from_slice(entry);
    }
    body.extend_from_slice(CLOSE);
    (
        [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
        Bytes::from(body),
    )
        .into_response()
}

/// `reads`, if the batch as a whole can be run: between 1 and
/// [`MAX_REQUESTS`] of them, each with its own id.
fn checked(reads: Vec<Read>) -> Result<Vec<Read>, ApiError> {
    let invalid = |message: String| {
        ApiError::new(ErrorCode::InvalidParameter, message)
            .with_hint("send `{\"requests\": [{\"id\": \"a\", \"path\": \"/_api/v1/...\"}]}`")
    };
    if reads.is_empty() || reads.len() > MAX_REQUESTS {
        return Err(invalid(format!(
            "a batch holds 1 to {MAX_REQUESTS} requests, not {}",
            reads.len()
        )));
    }
    let mut ids = BTreeSet::new();
    for read in &reads {
        if read.id.is_empty() || read.id.len() > MAX_ID_BYTES {
            return Err(invalid(format!("each `id` is 1 to {MAX_ID_BYTES} bytes")));
        }
        if !ids.insert(read.id.as_str()) {
            return Err(invalid(format!("the id `{}` is given twice", read.id)));
        }
    }
    Ok(reads)
}

fn invalid_path(message: impl Into<std::borrow::Cow<'static, str>>) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, message)
        .with_hint("give the `GET` path as `/_api/v1/...`, with only the query parameters its endpoint documents")
}

/// `path` as the URI of the read it stands for, or why it is refused
/// without being dispatched: the answers the router gives a path it has no
/// route or no `GET` for, and `invalid_parameter` for anything a lone `GET`
/// of a JSON endpoint couldn't be. Never a host, a scheme or a fragment,
/// so a read can't leave this server's API.
fn target(table: &[Route], path: &str) -> Result<Uri, ApiError> {
    if path.len() > MAX_PATH_BYTES {
        return Err(invalid_path(format!("a `path` is at most {MAX_PATH_BYTES} bytes")));
    }
    if !path.bytes().all(|b| b.is_ascii_graphic() && b != b'#' && b != b'\\') {
        return Err(invalid_path(
            "a `path` is printable ASCII without `#` or `\\`; percent-encode the rest",
        ));
    }
    let (resource, query) = path.split_once('?').map_or((path, None), |(r, q)| (r, Some(q)));
    let Some(resource) = resource.strip_prefix(PREFIX).filter(|rest| rest.starts_with('/')) else {
        return Err(invalid_path("a `path` starts with `/_api/v1/`"));
    };
    if resource == PATH {
        return Err(invalid_path("a batch can't hold another batch"));
    }
    if resource[1..].split('/').any(|segment| !plain_segment(segment)) {
        return Err(invalid_path(
            "a `path` has no empty, `.` or `..` segment and no broken percent-encoding",
        ));
    }
    let params = match routes::target(table, resource) {
        Target::Missing => return Err(super::no_such_endpoint()),
        Target::NotRead => return Err(super::wrong_method()),
        Target::Binary => {
            return Err(invalid_path(
                "this endpoint answers a file, not JSON; GET it on its own",
            ));
        }
        Target::Json(params) => params,
    };
    let mut seen = BTreeSet::new();
    for (name, _) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        if !params.contains(&name.as_ref()) {
            return Err(invalid_path(format!("this endpoint takes no `{name}` parameter")));
        }
        if !seen.insert(name.clone()) {
            return Err(invalid_path(format!("`{name}` is given twice")));
        }
    }
    Uri::try_from(path).map_err(|_| invalid_path("the `path` is not a valid URI path"))
}

/// Not empty, not `.` or `..` however its dots are spelt, and every `%`
/// followed by two hex digits.
fn plain_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    let escapes_ok = bytes.iter().enumerate().all(|(i, &b)| {
        b != b'%'
            || bytes
                .get(i + 1..i + 3)
                .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
    });
    let dots = segment.to_ascii_lowercase().replace("%2e", ".");
    escapes_ok && !segment.is_empty() && dots != "." && dots != ".."
}

/// The `GET` of `uri` as a request of its own from the batch's client,
/// acting as `principal`. Nothing else of the batch's request comes along:
/// no credential, cookie, `Idempotency-Key` or `If-Match`.
fn sub_request(parts: &Parts, principal: &ApiPrincipal, uri: Uri) -> Request {
    let mut request = Request::new(Body::empty());
    *request.uri_mut() = uri;
    for name in FORWARDED {
        for value in parts.headers.get_all(name) {
            request.headers_mut().append(name, value.clone());
        }
    }
    if let Some(info) = parts.extensions.get::<ConnectInfo<SocketAddr>>() {
        request.extensions_mut().insert(*info);
    }
    request.extensions_mut().insert(principal.delegate());
    request
}

/// The entry of the read `id` answered with `response`, serialized. An
/// answer over `cap` (only one the size cap passes through whole, such as
/// the OpenAPI document) is `response_too_large`, as it would be anywhere
/// but there.
async fn entry(id: &str, response: Response, cap: usize) -> Vec<u8> {
    let (parts, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, cap).await {
        Ok(bytes) => bytes,
        Err(e) if limits::over_limit(&e) => return too_large(id),
        Err(e) => return error_entry(id, &ApiError::internal(&anyhow::Error::new(e))),
    };
    let body = match serde_json::from_slice(&bytes) {
        Ok(body) => body,
        Err(e) => {
            error!(error = %e, "a batched read answered something other than JSON");
            return error_entry(id, &ApiError::new(ErrorCode::Internal, "internal error"));
        }
    };
    let headers = KEPT
        .iter()
        .filter_map(|&name| Some((name, parts.headers.get(name)?.to_str().ok()?)))
        .collect();
    serialize(&Entry {
        id,
        status: parts.status.as_u16(),
        headers,
        body,
    })
}

fn too_large(id: &str) -> Vec<u8> {
    let error = ApiError::new(
        ErrorCode::ResponseTooLarge,
        "this answer would take the batch past what this server sends at once",
    )
    .with_hint("read it on its own, or in a batch with fewer or narrower reads");
    error_entry(id, &error)
}

fn error_entry(id: &str, error: &ApiError) -> Vec<u8> {
    serialize(&Entry {
        id,
        status: error.code().status().as_u16(),
        headers: BTreeMap::new(),
        body: serde_json::json!({
            "code": error.code().as_str(),
            "message": error.message(),
            "hint": error.hint(),
        }),
    })
}

fn serialize(entry: &Entry<'_>) -> Vec<u8> {
    serde_json::to_vec(entry).unwrap_or_else(|_| br#"{"id":null,"status":500,"headers":{},"body":null}"#.to_vec())
}
