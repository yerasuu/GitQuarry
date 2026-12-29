//! `/_api/v1/tokens` and `/_api/v1/tokens/{token_uid}…`: the owner's own
//! tokens (`account:*`), and for an instance admin anyone's (`admin:*`).
//! A token's secret is shown once, when `/_account/pat` mints it, and its
//! hash never: nothing here answers either.

use super::{PathUids, edit_conflict, forbidden, invalid, require_any};
use crate::api::audit;
use crate::api::auth::{ApiPrincipal, Level, path_covers};
use crate::api::cursor::{self, Page, PageRequest};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::resource::{Id, IfMatch, Resource, Stamps};
use crate::api::token_lifetime::kept_after_revoke;
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::domain::pat::{self, Renewal, RenewalError};
use crate::auth::entities::{ApiScope, Permission, PersonalAccessToken};
use crate::storage::uid::Uid;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::Arc;

/// A token's own fields, after the [`Resource`] envelope. `scopes` is
/// `null` for a git token.
#[derive(Serialize)]
pub(in crate::api) struct TokenBody {
    owner_uid: Uid,
    label: String,
    kind: &'static str,
    scopes: Option<BTreeSet<ApiScope>>,
    repos: Vec<TokenRepo>,
    expires_at: Option<String>,
    last_used_at: Option<String>,
    /// The token this request authenticated with.
    current: bool,
}

/// `paths` is `null` when the whole repo is open to the token.
#[derive(Serialize)]
struct TokenRepo {
    repo_uid: Uid,
    ceiling: Permission,
    paths: Option<BTreeSet<String>>,
}

fn token_resource(headers: &HeaderMap, principal: &ApiPrincipal, token: &PersonalAccessToken) -> Resource<TokenBody> {
    let grant = token.api.as_ref();
    let body = TokenBody {
        owner_uid: token.owner_uid.clone(),
        label: token.label.clone(),
        kind: if grant.is_some() { "api" } else { "git" },
        scopes: grant.map(|grant| grant.scopes.clone()),
        repos: token
            .scopes
            .iter()
            .map(|(repo_uid, &ceiling)| TokenRepo {
                repo_uid: repo_uid.clone(),
                ceiling,
                paths: grant.and_then(|grant| grant.paths.get(repo_uid)).cloned(),
            })
            .collect(),
        expires_at: token.expires_at.clone(),
        last_used_at: token.last_used_at.clone(),
        current: token.uid == principal.token().uid,
    };
    let stamps = Stamps {
        created: Some(token.created_at.clone()).filter(|at| !at.is_empty()),
        updated: None,
    };
    let id = (Id::Uid(token.uid.clone()), format!("/tokens/{}", token.uid));
    Resource::new(headers, Some(id), stamps, None, body)
}

fn no_such_token() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such token for this token")
        .with_hint("`GET /_api/v1/tokens` lists your own tokens; another user's need an admin token with `admin:read`")
}

/// Whether the request may act on `token` at `level`: its own owner's with
/// `account:<level>`, anyone's as an instance admin with `admin:<level>`.
fn may(principal: &ApiPrincipal, token: &PersonalAccessToken, level: Level) -> bool {
    (token.owner_uid == principal.user().uid && principal.account(level)) || principal.instance_admin(level)
}

/// The token the path names, if the request may see it; anything else is
/// the one [`no_such_token`], so a token can't learn which uids exist.
async fn visible_token(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    uids: &PathUids,
) -> Result<PersonalAccessToken, ApiError> {
    let uid = uids.get("token_uid").ok_or_else(no_such_token)?;
    let token = access::get_pat(ctx.backend().as_ref(), &ctx.cipher, uid.as_str())
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(no_such_token)?;
    if may(principal, &token, Level::Read) {
        Ok(token)
    } else {
        Err(no_such_token())
    }
}

/// One page of `owner_uid`'s tokens in uid order, under the cursor scope
/// `scope`.
async fn token_page(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    headers: &HeaderMap,
    page: &PageRequest,
    owner_uid: &Uid,
    scope: &str,
) -> Result<Response, ApiError> {
    let after = page.position(&ctx.cipher, scope)?;
    let mut tokens = access::list_tokens_for_owner(ctx.backend().as_ref(), &ctx.cipher, owner_uid)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    tokens.sort_by(|a, b| a.uid.cmp(&b.uid));
    let mut remaining = tokens
        .iter()
        .filter(|token| after.as_deref().is_none_or(|after| token.uid.as_str() > after));
    let mut items = Vec::with_capacity(page.limit().min(tokens.len()));
    let mut last = None;
    for token in remaining.by_ref().take(page.limit()) {
        last = Some(&token.uid);
        items.push(token_resource(headers, principal, token));
    }
    let next_cursor = match (remaining.next(), last) {
        (Some(_), Some(last)) => Some(cursor::seal(&ctx.cipher, scope, last.as_str())?),
        _ => None,
    };
    Ok(Json(Page { items, next_cursor }).into_response())
}

/// `GET /_api/v1/tokens`: one page of the owner's own tokens, git and API
/// alike, in uid order. Needs `account:read`.
pub(in crate::api) async fn list_tokens(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    page: PageRequest,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if !principal.account(Level::Read) {
        return Err(forbidden(
            "listing your tokens needs the `account:read` scope",
            "use a token with `account:read`",
        ));
    }
    let scope = format!("tokens.list:{}", principal.token().uid);
    let owner = principal.user().uid.clone();
    token_page(&ctx, &principal, &headers, &page, &owner, &scope).await
}

/// `GET /_api/v1/users/{user_uid}/tokens`: one page of that user's tokens:
/// the owner's own with `account:read`, anyone's for an instance admin with
/// `admin:read`. An unknown user is `not_found`; another user's tokens
/// without `admin:read` are `forbidden`, since a user is no secret.
pub(in crate::api) async fn list_user_tokens(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    page: PageRequest,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_any(&principal, Level::Read)?;
    let user = super::users::lookup(&ctx, &uids).await?;
    let own = user.uid == principal.user().uid && principal.account(Level::Read);
    if !own && !principal.instance_admin(Level::Read) {
        return Err(forbidden(
            "another user's tokens are for instance admins",
            "use an admin's token with `admin:read`",
        ));
    }
    let scope = format!("users.tokens:{}:{}", principal.token().uid, user.uid);
    token_page(&ctx, &principal, &headers, &page, &user.uid, &scope).await
}

/// `GET /_api/v1/tokens/{token_uid}`: one token, with an `ETag`.
pub(in crate::api) async fn view_token(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_any(&principal, Level::Read)?;
    let token = visible_token(&ctx, &principal, &uids).await?;
    token_resource(&headers, &principal, &token).tagged(StatusCode::OK)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoFields {}

/// `DELETE /_api/v1/tokens/{token_uid}`: revokes it, as `/_account/pat`
/// does, and answers it as it was. The owner's own with `account:write`,
/// anyone's for an instance admin with `admin:write`. Revoking the calling
/// token is allowed, as `DELETE /tokens/self` is.
pub(in crate::api) async fn revoke_token(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    require_any(&principal, Level::Write)?;
    let token = visible_token(&ctx, &principal, &uids).await?;
    if !may(&principal, &token, Level::Write) {
        return Err(forbidden(
            "revoking this token needs `account:write`, or `admin:write` for another user's",
            "use a token with the write scope",
        ));
    }
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            let current = token_resource(headers, principal, &token);
            if_match.check(&current.etag()?)?;
            if mode == Mode::Apply {
                let revoked = pat::revoke(ctx, &token.owner_uid, token.uid.as_str(), false).await;
                let kept = kept_after_revoke(revoked)?;
                let detail = Some(format!("token={} owner={}", token.uid, token.owner_uid));
                if token.uid == principal.token().uid {
                    // The trail `record_account` writes to went with the
                    // token, so only the instance-wide one is left.
                    crate::storage::audit::record(
                        ctx.backend().as_ref(),
                        &ctx.cipher,
                        &principal.user().username,
                        "pat.revoke",
                        token.uid.as_str(),
                        detail,
                    )
                    .await;
                } else {
                    audit::record_account(ctx, principal, "pat.revoke", token.uid.as_str(), detail).await;
                }
                if let Some(kept) = kept {
                    return Err(kept);
                }
            }
            Ok(Json(current).into_response())
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenewBody {
    days: Option<u32>,
}

/// Whether `other` reaches nothing `caller` doesn't: no scope it lacks, no
/// repo it doesn't name or names at a lower ceiling, no path outside its
/// own path list. Keeps a token from extending the life of a wider one.
fn covers(caller: &PersonalAccessToken, other: &PersonalAccessToken) -> bool {
    if caller.uid == other.uid {
        return true;
    }
    let (Some(mine), Some(theirs)) = (caller.api.as_ref(), other.api.as_ref()) else {
        return false;
    };
    theirs.scopes.is_subset(&mine.scopes)
        && other.scopes.iter().all(|(repo, ceiling)| {
            let within = caller.scopes.get(repo).is_some_and(|mine| mine >= ceiling);
            let paths = match mine.paths.get(repo) {
                None => true,
                Some(allowed) => theirs.paths.get(repo).is_some_and(|paths| {
                    paths
                        .iter()
                        .all(|path| allowed.iter().any(|prefix| path_covers(prefix, path)))
                }),
            };
            within && paths
        })
}

#[derive(Serialize)]
struct Renewed {
    token_uid: Uid,
    previous_expires_at: Option<String>,
    expires_at: String,
    max_lifetime_days: Option<u32>,
}

fn renewal_refused(refused: RenewalError) -> ApiError {
    match refused {
        RenewalError::Lifetime(_) => {
            invalid(refused.to_string()).with_hint("ask for fewer `days`, or leave `days` out for the default")
        }
        RenewalError::PastCap { .. } | RenewalError::NoCreationTime | RenewalError::Expired => {
            ApiError::new(ErrorCode::Forbidden, refused.to_string())
                .with_hint("create a new token (/_account/pat, or `gitquarry token create` on the server)")
        }
    }
}

/// `POST /_api/v1/tokens/{token_uid}/renew` (`{days?}`): as
/// `POST /tokens/self/renew`, for another of the owner's own tokens, with
/// `account:write`. Only a token this one covers: an API token whose
/// scopes, repos, ceilings and paths are all within this one's, so a token
/// can't keep a wider one alive. An admin renews nobody else's.
pub(in crate::api) async fn renew_token(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    require_any(&principal, Level::Write)?;
    let token = visible_token(&ctx, &principal, &uids).await?;
    if token.owner_uid != principal.user().uid || !principal.account(Level::Write) {
        return Err(forbidden(
            "renewing a token needs `account:write`, and only reaches your own",
            "the token's owner renews it",
        ));
    }
    if !covers(principal.token(), &token) {
        return Err(forbidden(
            "this token can't renew a token that reaches more than it does",
            "renew it with itself (`POST /tokens/self/renew`) or with a token that covers it",
        ));
    }
    let (ctx, principal) = (&ctx, &principal);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body: RenewBody = parse(&body)?;
            let (previous, expires_at) = match mode {
                Mode::DryRun => (
                    token.expires_at.clone(),
                    pat::renewal_expires_at(ctx, &token, body.days).map_err(renewal_refused)?,
                ),
                Mode::Apply => match pat::renew(ctx, &token.uid, body.days)
                    .await
                    .map_err(|e| ApiError::internal(&e))?
                {
                    Renewal::Renewed { previous, expires_at } => {
                        let detail = Some(format!("token={} expires_at={expires_at}", token.uid));
                        audit::record_account(ctx, principal, "pat.renew", token.uid.as_str(), detail).await;
                        (previous, expires_at)
                    }
                    Renewal::Refused(refused) => return Err(renewal_refused(refused)),
                    Renewal::Gone => return Err(no_such_token()),
                    Renewal::Conflict => return Err(edit_conflict("token")),
                },
            };
            let answer = Renewed {
                token_uid: token.uid.clone(),
                previous_expires_at: previous,
                expires_at,
                max_lifetime_days: ctx.api_limits.max_token_lifetime_days(),
            };
            Ok(Json(answer).into_response())
        })
        .await;
    Ok(response)
}
