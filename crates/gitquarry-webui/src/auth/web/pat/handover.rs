//! What `gq auth login --web` calls, with no credential: `POST /_login/gq` to
//! ask for a login and `POST /_login/gq/token` for what became of it. See
//! [`gitquarry_core::auth::gq_login`] for what each value of theirs is for.
//!
//! Both take JSON alone, which another site's page can't send without asking
//! first, and answer it in the API's error shape. The token is made here, when
//! it is collected, and this answer is the only place its secret is ever in.

use super::plan::refusal;
use crate::webui::State_;
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::http::{Extensions, HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use gitquarry_core::api::error::{ApiError, ErrorCode};
use gitquarry_core::api::limits;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat;
use gitquarry_core::auth::gq_login::{APPROVE_WITHIN, Approval, Challenge, Collected, POLL_EVERY, Refused, Request};
use gitquarry_core::auth::token_permissions::{TokenUse, USES};
use gitquarry_core::validate::sanitize_path;
use gitquarry_i18n::Locale;
use serde::Deserialize;
use serde_json::{Value, json};

/// Room for [`MAX_NAMES`] names of a usual length.
pub(crate) const MAX_BODY_BYTES: usize = 8 * 1024;
/// Repos or groups one login may ask for.
const MAX_NAMES: usize = 20;
const MAX_DEVICE_LEN: usize = 64;

/// A field this server doesn't know is refused: leaving it out could give a
/// token other than the one asked for.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Start {
    challenge: String,
    #[serde(rename = "use")]
    token_use: String,
    #[serde(default)]
    repos: Vec<String>,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    device: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Collect {
    code: String,
    verifier: String,
}

pub(crate) async fn handler_start(
    axum::extract::State(ctx): State_,
    headers: HeaderMap,
    extensions: Extensions,
    body: Result<Json<Start>, JsonRejection>,
) -> Response {
    let address = limits::client(&ctx, &headers, &extensions);
    answer(start(&ctx, address, body))
}

fn start(
    ctx: &AppContext,
    address: String,
    body: Result<Json<Start>, JsonRejection>,
) -> Result<Value, (ApiError, Option<u64>)> {
    let Json(asked) = body.map_err(|_| malformed())?;
    let challenge =
        Challenge::parse(&asked.challenge).ok_or_else(|| invalid("`challenge` is a SHA-256 in lowercase hex"))?;
    let token_use =
        api_use(&asked.token_use).ok_or_else(|| invalid("`use` is not a use of an API token this server knows"))?;
    let request = Request {
        token_use,
        repos: names(asked.repos)?,
        groups: names(asked.groups)?,
        device: asked.device.map(device).transpose()?,
        address,
    };
    let started = ctx.gq_logins.start(challenge, request).map_err(refused)?;
    Ok(json!({
        "code": started.code,
        "confirmation": started.confirmation,
        "expires_in": APPROVE_WITHIN.as_secs(),
        "interval": POLL_EVERY.as_secs(),
    }))
}

pub(crate) async fn handler_token(
    axum::extract::State(ctx): State_,
    headers: HeaderMap,
    extensions: Extensions,
    body: Result<Json<Collect>, JsonRejection>,
) -> Response {
    let address = limits::client(&ctx, &headers, &extensions);
    answer(collect(&ctx, &address, body).await)
}

async fn collect(
    ctx: &AppContext,
    address: &str,
    body: Result<Json<Collect>, JsonRejection>,
) -> Result<Value, (ApiError, Option<u64>)> {
    let Json(asked) = body.map_err(|_| malformed())?;
    let collected = ctx.gq_logins.collect(address, &asked.code, &asked.verifier);
    match collected.map_err(refused)? {
        Collected::Waiting => Ok(json!({ "status": "pending" })),
        Collected::Denied => Ok(json!({ "status": "denied" })),
        Collected::Approved(approval) => make(ctx, *approval).await.map_err(|e| (e, None)),
    }
}

/// Makes the token its owner approved. The login is spent by now, whatever
/// comes of this.
async fn make(ctx: &AppContext, approval: Approval) -> Result<Value, ApiError> {
    let owner = access::resolve_user_uid(ctx.latest_backend().as_ref(), &ctx.cipher, &approval.owner)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .filter(|owner| owner.session_epoch == approval.session_epoch)
        .ok_or_else(gone)?;
    let created = pat::create_over(
        ctx,
        &owner.uid,
        &approval.label,
        approval.selection,
        Some(approval.api),
        approval.lifetime,
    )
    .await;
    let certain = pat::created_nothing(&created);
    let (token, secret) = created
        .map_err(|e| {
            if certain {
                ApiError::new(ErrorCode::InvalidParameter, refusal(&e, Locale::En)).with_hint(START_AGAIN)
            } else {
                ApiError::internal(&e)
            }
        })?
        .ok_or_else(|| ApiError::new(ErrorCode::EditConflict, "no token was made").with_hint(START_AGAIN))?;
    pat::record_created(ctx, &owner.username, &token, approval.by).await;
    Ok(json!({
        "status": "approved",
        "token": secret,
        "token_uid": token.uid,
        "label": token.label,
        "user": owner.username,
        "expires_at": token.expires_at,
    }))
}

const START_AGAIN: &str = "run `gq auth login --web` again";

/// `gq` refuses a git token, so its uses aren't offered.
fn api_use(name: &str) -> Option<&'static TokenUse> {
    USES.iter()
        .find(|known| known.name == name && !known.permissions.is_empty())
}

fn names(asked: Vec<String>) -> Result<Vec<String>, (ApiError, Option<u64>)> {
    if asked.len() > MAX_NAMES {
        return Err(invalid("a login asks for 20 repos and 20 groups at most"));
    }
    asked
        .iter()
        .map(|name| sanitize_path(name).map_err(|_| invalid("`repos` and `groups` hold names, as `team/api`")))
        .collect()
}

/// Only what a host name is made of: the page shows it, and a sentence there
/// could pass for one of the page's own.
fn device(name: String) -> Result<String, (ApiError, Option<u64>)> {
    let valid = (1..=MAX_DEVICE_LEN).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    valid
        .then_some(name)
        .ok_or_else(|| invalid("`device` is a host name of up to 64 characters"))
}

fn invalid(message: &'static str) -> (ApiError, Option<u64>) {
    (
        ApiError::new(ErrorCode::InvalidParameter, message).with_hint("see docs/api.md"),
        None,
    )
}

/// Without the parser's own words, which quote the body.
fn malformed() -> (ApiError, Option<u64>) {
    invalid("the body is not the JSON this endpoint takes")
}

fn gone() -> ApiError {
    ApiError::new(
        ErrorCode::NotFound,
        "no such login: it expired, was used already, or this is not its verifier",
    )
    .with_hint(START_AGAIN)
}

fn refused(refused: Refused) -> (ApiError, Option<u64>) {
    match refused {
        Refused::Gone | Refused::WrongConfirmation => (gone(), None),
        Refused::TooMany { retry_after } => (
            ApiError::new(ErrorCode::RateLimited, "too many logins from this address")
                .with_hint("wait the seconds `Retry-After` gives, then retry"),
            Some(retry_after),
        ),
    }
}

fn answer(result: Result<Value, (ApiError, Option<u64>)>) -> Response {
    let mut response = match result {
        Ok(body) => Json(body).into_response(),
        Err((error, retry_after)) => {
            let mut response = error.into_response();
            if let Some(seconds) = retry_after {
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
            }
            response
        }
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
