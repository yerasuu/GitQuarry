//! `/_api/v1/tokens/self/renew` and `DELETE /_api/v1/tokens/self`: how long
//! the calling token lives (kb #434). Both act on the token that
//! authenticated the request and nothing else, need no particular scope,
//! and never touch its scopes, repos or paths.

use super::auth::ApiPrincipal;
use super::error::{ApiError, ErrorCode};
use super::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::auth::domain::pat::{self, Renewal, RenewalError};
use crate::storage::audit;
use crate::storage::token_audit::{self, TokenEvent};
use crate::storage::uid::Uid;
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenewBody {
    /// `pat::DEFAULT_LIFETIME_DAYS`, or the operator maximum when lower,
    /// when absent.
    days: Option<u32>,
}

/// `max_lifetime_days` is `null` when the operator sets no maximum.
#[derive(Serialize)]
struct Renewed<'a> {
    token_uid: &'a Uid,
    previous_expires_at: Option<&'a str>,
    expires_at: String,
    max_lifetime_days: Option<u32>,
}

#[derive(Serialize)]
struct Revoked<'a> {
    token_uid: &'a Uid,
    label: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoFields {}

/// Too many `days` is the request's fault; a token past its renewal cap
/// can't be helped by any request, so that is `forbidden`.
fn renewal_refused(refused: RenewalError) -> ApiError {
    match refused {
        RenewalError::Lifetime(_) => ApiError::new(ErrorCode::InvalidParameter, refused.to_string())
            .with_hint("ask for fewer `days`, or leave `days` out for the default"),
        RenewalError::PastCap { .. } => ApiError::new(ErrorCode::Forbidden, refused.to_string()).with_hint(
            "ask for fewer `days`, or create a new token (/_account/pat, or `gitquarry token create` on the server)",
        ),
        RenewalError::PastCut { .. } | RenewalError::PastRenewer { .. } => {
            ApiError::new(ErrorCode::Forbidden, refused.to_string()).with_hint(
                "ask for fewer `days`; the token's owner extends it on /_account/pat, confirming who they are",
            )
        }
        RenewalError::NoCreationTime | RenewalError::Expired => {
            ApiError::new(ErrorCode::Forbidden, refused.to_string())
                .with_hint("create a new token (/_account/pat, or `gitquarry token create` on the server)")
        }
    }
}

/// Answered as the extractor answers a token it no longer finds, so a
/// renewal racing a revocation learns nothing more than the next request
/// would.
fn token_gone() -> ApiError {
    ApiError::new(ErrorCode::InvalidToken, "the bearer token is not valid")
}

/// `POST /_api/v1/tokens/self/renew` (`{days?}`): sets the calling token's
/// `expires_at` to `days` from now, bounded by `[api]
/// max_token_lifetime_days` and, under that maximum, by the token's
/// creation plus it (`pat::renewal_expires_at`). An expired token can't
/// call it, since it no longer authenticates.
pub(super) async fn renew(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let (ctx, principal) = (&ctx, &principal);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body: RenewBody = parse(&body)?;
            let token = principal.token();
            let (previous, expires_at) = match mode {
                Mode::DryRun => (
                    token.expires_at.clone(),
                    pat::renewal_expires_at(ctx, token, body.days).map_err(renewal_refused)?,
                ),
                Mode::Apply => match pat::renew(ctx, &token.uid, body.days)
                    .await
                    .map_err(|e| ApiError::internal(&e))?
                {
                    Renewal::Renewed { previous, expires_at } => {
                        audit::record(
                            ctx.backend().as_ref(),
                            &ctx.cipher,
                            &principal.user().username,
                            "pat.renew",
                            token.uid.as_str(),
                            Some(format!("token={} expires_at={expires_at}", token.uid)),
                        )
                        .await;
                        let event = TokenEvent {
                            action: "pat.renew".to_string(),
                            request_id: principal.request_id().map(str::to_string),
                            ..Default::default()
                        };
                        token_audit::record(ctx.backend().as_ref(), &ctx.cipher, &token.uid, event).await;
                        (previous, expires_at)
                    }
                    Renewal::Refused(refused) => return Err(renewal_refused(refused)),
                    Renewal::Gone => return Err(token_gone()),
                    Renewal::Conflict => {
                        return Err(
                            ApiError::new(ErrorCode::EditConflict, "the token changed while this request ran")
                                .with_hint("retry under a new Idempotency-Key"),
                        );
                    }
                },
            };
            let answer = Renewed {
                token_uid: &token.uid,
                previous_expires_at: previous.as_deref(),
                expires_at,
                max_lifetime_days: ctx.api_limits.max_token_lifetime_days(),
            };
            Ok(Json(answer).into_response())
        })
        .await;
    Ok(response)
}

/// What to answer, once it is audited, to a revocation that left something
/// behind in the bucket; `None` if it left nothing.
///
/// # Errors
///
/// The token wasn't revoked.
pub(super) fn kept_after_revoke(revoked: anyhow::Result<()>) -> Result<Option<ApiError>, ApiError> {
    let Err(e) = revoked else {
        return Ok(None);
    };
    let internal = ApiError::internal(&e);
    if !e.is::<pat::ArchivedTokenKept>() {
        return Err(internal);
    }
    let kept = "the token was revoked, but the bucket kept a sealed copy of a revoked token's hash";
    Ok(Some(ApiError::new(ErrorCode::Internal, kept).with_hint(
        "an operator purges it with `gitquarry fsck --archived-credentials --apply`; the server log says why it stayed",
    )))
}

/// `DELETE /_api/v1/tokens/self`: revokes the calling token. Its next use
/// gets the `invalid_token` an unknown secret gets.
pub(super) async fn revoke(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let (ctx, principal) = (&ctx, &principal);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            let token = principal.token();
            if mode == Mode::Apply {
                let revoked = pat::revoke(ctx, &principal.user().uid, token.uid.as_str(), false).await;
                let kept = kept_after_revoke(revoked)?;
                audit::record(
                    ctx.backend().as_ref(),
                    &ctx.cipher,
                    &principal.user().username,
                    "pat.revoke",
                    token.uid.as_str(),
                    Some(format!("token={}", token.uid)),
                )
                .await;
                if let Some(kept) = kept {
                    return Err(kept);
                }
            }
            let answer = Revoked {
                token_uid: &token.uid,
                label: &token.label,
            };
            Ok(Json(answer).into_response())
        })
        .await;
    Ok(response)
}
