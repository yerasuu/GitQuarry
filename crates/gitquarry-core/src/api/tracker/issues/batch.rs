//! `POST /_api/v1/repos/{uid}/issues/batch` (tracker plan #531, G5): up to
//! [`MAX_OPERATIONS`] issue writes in one request, so an agent triaging a
//! repo files, edits, closes and comments without a round trip each.
//!
//! The gate is opened once, for the whole batch, as for any write here.
//! Each operation then runs in order through the same code as its own
//! endpoint ([`super::write`], [`super::comments`]), with the same
//! validation, `edit_conflict` and audit entry, as the token's owner; its
//! fields are that endpoint's body plus `op`, `number` and, for an edit,
//! `if_match`, so a field naming an actor or author is refused as unknown,
//! as it is there. Nothing is transactional: an operation that fails gets
//! its error as its result and the rest still run, and those that ran stay
//! written whatever follows.
//!
//! As with the read batch ([`crate::api::batch`]), each operation counts
//! once more against the token's rate, so batching never stretches it, and
//! the whole answer is held to `[api] max_response_bytes`: an operation
//! whose answer would take it past that keeps its status and headers but
//! has its body left out (`body_omitted`), since unlike a read it can't be
//! answered with an error once it has been written. A batch too long for
//! even that is refused before anything runs.

use super::comments::{CommentInput, comment};
use super::write::{CreateInput, EditInput, change_status, create_issue, edit_issue};
use super::{NoFields, Previewed, Writer, expected_version, no_such_issue};
use crate::api::auth::ApiPrincipal;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::limits;
use crate::api::repos::RepoUid;
use crate::api::resource::Operation;
use crate::api::tracker::Gate;
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use gitquarry_wire::tracker::IssueStatus;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

pub const MAX_OPERATIONS: usize = 100;

/// Room kept in the answer for each operation's result with its body left
/// out; far above its status, `ETag` and `Location`.
const RESERVED_BYTES: usize = 512;

/// The headers of an operation's answer its result keeps.
const KEPT: [header::HeaderName; 2] = [header::ETAG, header::LOCATION];

const OPEN: &[u8] = br#"{"results":["#;
const CLOSE: &[u8] = b"]}";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchInput {
    /// Raw, so a malformed operation fails alone instead of the batch.
    operations: Vec<Value>,
}

#[derive(Serialize)]
struct Entry<'a> {
    index: usize,
    status: u16,
    headers: BTreeMap<&'static str, &'a str>,
    body: &'a Value,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    body_omitted: bool,
}

/// `POST /_api/v1/repos/{uid}/issues/batch`. With `dry_run=true` every
/// operation is checked against the issues as those before it would have left
/// them, except that one a `create` would file has no number yet to be named
/// by; an `Idempotency-Key` replays the whole answer.
pub(in crate::api) async fn batch(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Write).await?;
    let w = Writer {
        ctx: &ctx,
        principal: &principal,
        gate: &gate,
        headers: &headers,
    };
    let response = write
        .run(w.ctx, w.principal, |mode, body| async move {
            let operations = parse::<BatchInput>(&body)?.operations;
            w.gate.target.require_unarchived()?;
            run(w, mode, operations).await
        })
        .await;
    Ok(response)
}

async fn run(w: Writer<'_>, mode: Mode, operations: Vec<Value>) -> Result<Response, ApiError> {
    let cap = w.ctx.api_limits.max_response_bytes();
    let count = operations.len();
    let mut used = OPEN.len() + CLOSE.len() + count.saturating_sub(1);
    if count == 0 || count > MAX_OPERATIONS {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            format!("a batch holds 1 to {MAX_OPERATIONS} operations, not {count}"),
        )
        .with_hint("send `{\"operations\": [{\"op\": \"close\", \"number\": 12}]}`, splitting longer lists"));
    }
    let mut reserved = count * RESERVED_BYTES;
    if used + reserved > cap {
        let fits = cap.saturating_sub(used) / RESERVED_BYTES;
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            format!("this server's answer holds the results of at most {fits} operations"),
        )
        .with_hint("split the batch"));
    }
    let token = w.principal.token().uid.as_str();
    let mut entries = Vec::with_capacity(count);
    let mut previewed = Previewed::default();
    for (index, item) in operations.into_iter().enumerate() {
        reserved -= RESERVED_BYTES;
        let response = if w.ctx.api_limits.hit_token(token).exceeded() {
            limits::rate_limited("this token is over its request rate").into_response()
        } else {
            operation(w, mode, item, &mut previewed)
                .await
                .unwrap_or_else(IntoResponse::into_response)
        };
        let (full, omitted) = entry(index, response, cap).await;
        let entry = if used + full.len() + reserved <= cap {
            full
        } else {
            omitted
        };
        used += entry.len();
        entries.push(entry);
    }
    Ok(answer(&entries))
}

/// Runs one operation of the batch as its own endpoint would, after those that
/// left `earlier`.
async fn operation(w: Writer<'_>, mode: Mode, item: Value, earlier: &mut Previewed) -> Result<Response, ApiError> {
    let Value::Object(mut fields) = item else {
        return Err(invalid_operation("each operation is a JSON object"));
    };
    let Some(Value::String(op)) = fields.remove("op") else {
        return Err(invalid_operation("each operation names its `op`"));
    };
    match op.as_str() {
        "create" => create_issue(w, mode, input::<CreateInput>(fields)?, earlier).await,
        "edit" => {
            let number = number(&mut fields)?;
            let if_match = match fields.remove("if_match") {
                None | Some(Value::Null) => None,
                Some(Value::String(tag)) => Some(tag),
                Some(_) => {
                    return Err(ApiError::new(
                        ErrorCode::InvalidParameter,
                        "`if_match` is the `ETag` a read answered, as a string",
                    ));
                }
            };
            let input = input::<EditInput>(fields)?;
            let sent = expected_version(if_match.as_deref())?;
            edit_issue(w, mode, number, sent, input, earlier).await
        }
        "close" | "reopen" => {
            let number = number(&mut fields)?;
            input::<NoFields>(fields)?;
            let status = if op == "close" {
                IssueStatus::Closed
            } else {
                IssueStatus::Open
            };
            change_status(w, mode, number, status, earlier).await
        }
        "comment" => {
            let number = number(&mut fields)?;
            comment(w, mode, number, input::<CommentInput>(fields)?).await
        }
        _ => Err(invalid_operation(format!("`{op}` is not an operation"))),
    }
}

fn invalid_operation(message: impl Into<std::borrow::Cow<'static, str>>) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, message)
        .with_hint("`op` is one of `create`, `edit`, `close`, `reopen` or `comment`")
}

/// The operation's `number`, which a number the repo can't have answers as
/// the path of its own endpoint would: `not_found`.
fn number(fields: &mut Map<String, Value>) -> Result<u64, ApiError> {
    match fields.remove("number") {
        Some(Value::Number(n)) => match n.as_u64() {
            Some(0) => Err(no_such_issue()),
            Some(number) => Ok(number),
            None => Err(ApiError::new(
                ErrorCode::InvalidParameter,
                "`number` is an issue's number, from 1",
            )),
        },
        _ => Err(ApiError::new(
            ErrorCode::InvalidParameter,
            "this operation needs the issue's `number`",
        )),
    }
}

/// The rest of the operation's fields as its endpoint's body, parsed by the
/// same rules, unknown fields refused.
fn input<T: DeserializeOwned>(fields: Map<String, Value>) -> Result<T, ApiError> {
    let body = serde_json::to_vec(&fields).map_err(|e| ApiError::internal(&anyhow::Error::new(e)))?;
    parse(&Bytes::from(body))
}

/// The result of operation `index` that answered `response`, serialized:
/// whole, and with its body left out.
async fn entry(index: usize, response: Response, cap: usize) -> (Vec<u8>, Vec<u8>) {
    let (parts, body) = response.into_parts();
    let body = match axum::body::to_bytes(body, cap).await {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(anyhow::Error::new),
        Err(e) => Err(anyhow::Error::new(e)),
    };
    let (status, body) = match body {
        Ok(body) => (parts.status.as_u16(), body),
        Err(e) => {
            let error = ApiError::internal(&e.context("an issue batch operation answered no JSON"));
            let body = serde_json::json!({
                "code": error.code().as_str(),
                "message": error.message(),
                "hint": error.hint(),
            });
            (error.code().status().as_u16(), body)
        }
    };
    let headers: BTreeMap<_, _> = KEPT
        .iter()
        .filter_map(|name| Some((name.as_str(), parts.headers.get(name)?.to_str().ok()?)))
        .collect();
    let full = serialize(&Entry {
        index,
        status,
        headers: headers.clone(),
        body: &body,
        body_omitted: false,
    });
    let mut omitted = serialize(&Entry {
        index,
        status,
        headers,
        body: &Value::Null,
        body_omitted: true,
    });
    if omitted.len() > RESERVED_BYTES {
        omitted = serialize(&Entry {
            index,
            status,
            headers: BTreeMap::new(),
            body: &Value::Null,
            body_omitted: true,
        });
    }
    (full, omitted)
}

fn serialize(entry: &Entry<'_>) -> Vec<u8> {
    serde_json::to_vec(entry).unwrap_or_else(|_| {
        format!(r#"{{"index":{},"status":500,"headers":{{}},"body":null}}"#, entry.index).into_bytes()
    })
}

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
