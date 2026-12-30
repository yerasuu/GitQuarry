//! `/_api/v1/tokens` and `/_api/v1/tokens/{token_uid}…`: the owner's own
//! tokens (`tokens:*`), and for an instance admin anyone's (`admin_tokens:*`).
//! A token's secret is shown once, when `/_account/pat` mints it, and its
//! hash never: nothing here answers either.

use super::{PathUids, edit_conflict, forbidden, given, invalid, nullable, require_any};
use crate::api::audit;
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::{self, Page, PageRequest};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::parse_uid;
use crate::api::resource::{Id, IfMatch, Resource, Stamps};
use crate::api::token_grant::{GrantBody, GrantChange, Places, place_uids};
use crate::api::token_lifetime::kept_after_revoke;
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::domain::pat::{
    self, Edit, EditError, EditOutcome, Edited, Lifetime, Renewal, RenewalError, TokenRefusal, Widening,
};
use crate::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken};
use crate::auth::token_permissions::{Level, Subject};
use crate::storage::remote::WriteGuard;
use crate::storage::uid::Uid;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// A token's own fields, after the [`Resource`] envelope.
#[derive(Serialize)]
pub(in crate::api) struct TokenBody {
    owner_uid: Uid,
    label: String,
    kind: &'static str,
    #[serde(flatten)]
    grant: GrantBody,
    repos: Vec<TokenRepo>,
    namespaces: Vec<TokenPlace>,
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

/// By uid alone, as a repo: what it is called is for its owner's `whoami`.
#[derive(Serialize)]
struct TokenPlace {
    uid: Uid,
    ceiling: Permission,
}

fn token_resource(headers: &HeaderMap, principal: &ApiPrincipal, token: &PersonalAccessToken) -> Resource<TokenBody> {
    let grant = token.api.as_ref();
    let body = TokenBody {
        owner_uid: token.owner_uid.clone(),
        label: token.label.clone(),
        kind: if grant.is_some() { "api" } else { "git" },
        grant: GrantBody::from(token),
        repos: token
            .scopes
            .iter()
            .map(|(repo_uid, &ceiling)| TokenRepo {
                repo_uid: repo_uid.clone(),
                ceiling,
                paths: grant.and_then(|grant| grant.paths.get(repo_uid)).cloned(),
            })
            .collect(),
        namespaces: token
            .namespaces
            .iter()
            .map(|(uid, &ceiling)| TokenPlace {
                uid: uid.clone(),
                ceiling,
            })
            .collect(),
        expires_at: token.expires_at.clone(),
        last_used_at: token.last_used_at.clone(),
        current: token.uid == principal.token().uid,
    };
    let stamps = Stamps {
        created: Some(token.created_at.clone()).filter(|at| !at.is_empty()),
        updated: token.updated_at.clone(),
    };
    let id = (Id::Uid(token.uid.clone()), format!("/tokens/{}", token.uid));
    Resource::new(headers, Some(id), stamps, None, body)
}

fn no_such_token() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such token for this token").with_hint(
        "`GET /_api/v1/tokens` lists your own tokens; another user's need an admin token with `admin_tokens:read`",
    )
}

/// Whether the request may act on `token` at `level`: its own owner's with
/// `tokens:<level>`, anyone's as an instance admin with `admin_tokens:<level>`.
fn may(principal: &ApiPrincipal, token: &PersonalAccessToken, level: Level) -> bool {
    (token.owner_uid == principal.user().uid && principal.may(Subject::Tokens, level))
        || principal.may(Subject::AdminTokens, level)
}

/// A guard of a change to the token `uid` that the calling token still is what
/// it was when the change was decided. `None` if it is `uid` itself, which the
/// change reads and replaces at one version.
fn caller_guard(ctx: &Arc<AppContext>, principal: &ApiPrincipal, uid: &Uid) -> Option<WriteGuard> {
    if principal.token().uid == *uid {
        return None;
    }
    let before = principal.clone();
    Some(principal.account_guard(ctx, move |_ctx, principal| {
        let unchanged = principal.is_as_able_as(&before);
        async move { Ok(unchanged) }
    }))
}

/// The token the path names, whoever asks.
async fn named_token(ctx: &AppContext, uids: &PathUids) -> Result<PersonalAccessToken, ApiError> {
    let uid = uids.get("token_uid").ok_or_else(no_such_token)?;
    access::get_pat(ctx.backend().as_ref(), &ctx.cipher, uid.as_str())
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(no_such_token)
}

/// The token the path names, if the request may see it; anything else is
/// the one [`no_such_token`], so a token can't learn which uids exist.
async fn visible_token(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    uids: &PathUids,
) -> Result<PersonalAccessToken, ApiError> {
    let token = named_token(ctx, uids).await?;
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
/// alike, in uid order. Needs `tokens:read`.
pub(in crate::api) async fn list_tokens(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    page: PageRequest,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if !principal.may(Subject::Tokens, Level::Read) {
        return Err(forbidden(
            "listing your tokens needs the `tokens:read` permission",
            "use a token with `tokens:read`",
        ));
    }
    let scope = format!("tokens.list:{}", principal.token().uid);
    let owner = principal.user().uid.clone();
    token_page(&ctx, &principal, &headers, &page, &owner, &scope).await
}

/// `GET /_api/v1/users/{user_uid}/tokens`: one page of that user's tokens:
/// the owner's own with `tokens:read`, anyone's for an instance admin with
/// `admin_tokens:read`. An unknown user is `not_found`; another user's tokens
/// without `admin_tokens:read` are `forbidden`, since a user is no secret.
pub(in crate::api) async fn list_user_tokens(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    page: PageRequest,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_any(&principal, Subject::Tokens, Subject::AdminTokens, Level::Read)?;
    let user = super::users::lookup(&ctx, &uids).await?;
    let own = user.uid == principal.user().uid && principal.may(Subject::Tokens, Level::Read);
    if !own && !principal.may(Subject::AdminTokens, Level::Read) {
        return Err(forbidden(
            "another user's tokens are for instance admins",
            "use an admin's token with `admin_tokens:read`",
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
    require_any(&principal, Subject::Tokens, Subject::AdminTokens, Level::Read)?;
    let token = visible_token(&ctx, &principal, &uids).await?;
    token_resource(&headers, &principal, &token).tagged(StatusCode::OK)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoFields {}

/// `DELETE /_api/v1/tokens/{token_uid}`: revokes it, as `/_account/pat`
/// does, and answers it as it was. The owner's own with `tokens:write`,
/// anyone's for an instance admin with `admin_tokens:write`. Revoking the calling
/// token is allowed, as `DELETE /tokens/self` is.
pub(in crate::api) async fn revoke_token(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    require_any(&principal, Subject::Tokens, Subject::AdminTokens, Level::Write)?;
    let token = visible_token(&ctx, &principal, &uids).await?;
    if !may(&principal, &token, Level::Write) {
        return Err(forbidden(
            "revoking this token needs `tokens:write`, or `admin_tokens:write` for another user's",
            "use a token with that permission",
        ));
    }
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            let current = token_resource(headers, principal, &token);
            if_match.check(&current.etag()?)?;
            if mode == Mode::Apply {
                let guard = caller_guard(ctx, principal, &token.uid);
                let revoke = pat::revoke(ctx, &token.owner_uid, token.uid.as_str(), false);
                let revoked = ctx.while_allowed(guard.as_ref(), revoke).await?;
                let kept = kept_after_revoke(revoked)?;
                audit::record_token_revocation(ctx, principal, &token).await;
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
        RenewalError::PastCut { .. } => ApiError::new(ErrorCode::Forbidden, refused.to_string())
            .with_hint("ask for fewer `days`; the token's owner extends it on /_account/pat, confirming who they are"),
        RenewalError::PastRenewer { .. } => ApiError::new(ErrorCode::Forbidden, refused.to_string()).with_hint(
            "ask for `days` that end sooner, renew it with itself (`POST /tokens/self/renew`), or its owner extends \
             it on /_account/pat, confirming who they are",
        ),
        RenewalError::OwnerNotAdmin => ApiError::new(ErrorCode::Forbidden, refused.to_string()).with_hint(
            "take the `admin_*` permissions and `create_in` `instance` off the token (`PATCH /tokens/{token_uid}`, \
             /_account/pat, or `gitquarry token edit` on the server), or create a new token",
        ),
        RenewalError::PastCap { .. } | RenewalError::NoCreationTime | RenewalError::Expired => {
            ApiError::new(ErrorCode::Forbidden, refused.to_string())
                .with_hint("create a new token (/_account/pat, or `gitquarry token create` on the server)")
        }
        RenewalError::Uncovered => ApiError::new(ErrorCode::Forbidden, refused.to_string())
            .with_hint("renew it with itself (`POST /tokens/self/renew`) or with a token that covers it"),
    }
}

/// `POST /_api/v1/tokens/{token_uid}/renew` (`{days?}`): as
/// `POST /tokens/self/renew`, for another of the owner's own tokens, with
/// `tokens:write`. Only a token this one covers: an API token whose
/// permissions, repos, ceilings and paths are all within this one's, so a token
/// can't keep a wider one alive, and never past its own expiry, then or by
/// itself later ([`pat::renew_by_token`]). An admin renews nobody else's.
pub(in crate::api) async fn renew_token(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    require_any(&principal, Subject::Tokens, Subject::AdminTokens, Level::Write)?;
    let token = visible_token(&ctx, &principal, &uids).await?;
    if token.owner_uid != principal.user().uid || !principal.may(Subject::Tokens, Level::Write) {
        return Err(forbidden(
            "renewing a token needs `tokens:write`, and only reaches your own",
            "the token's owner renews it",
        ));
    }
    let (ctx, principal) = (&ctx, &principal);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body: RenewBody = parse(&body)?;
            let (previous, expires_at) = match mode {
                Mode::DryRun => {
                    let change = pat::preview_renewal(ctx, Some(principal.token()), token.clone(), body.days)
                        .await
                        .map_err(|e| ApiError::internal(&e))?
                        .map_err(renewal_refused)?;
                    let expires_at = change.after.expires_at.unwrap_or_default();
                    (change.before.expires_at, expires_at)
                }
                Mode::Apply => match ctx
                    .while_allowed(
                        caller_guard(ctx, principal, &token.uid).as_ref(),
                        pat::renew_by_token(ctx, principal.token(), &token.uid, body.days),
                    )
                    .await?
                    .map_err(|e| ApiError::internal(&e))?
                {
                    Renewal::Renewed { expires_at, change } => {
                        audit::record_token_renewal(ctx, principal, &change).await;
                        (change.before.expires_at, expires_at)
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
                max_lifetime_days: pat::max_days(ctx, token.api.as_ref()),
            };
            Ok(Json(answer).into_response())
        })
        .await;
    Ok(response)
}

/// `repos` and `namespaces` take the place of every one the token names; a repo
/// there with no `paths` keeps the path list it has, and `null` opens the whole
/// repo. The rest is a [`GrantChange`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditBody {
    label: Option<String>,
    scopes: Option<BTreeSet<ApiScope>>,
    #[serde(default, deserialize_with = "given")]
    permissions: Option<BTreeMap<String, String>>,
    #[serde(default, deserialize_with = "given")]
    create_in: Option<Places>,
    #[serde(default, deserialize_with = "given")]
    packages_in: Option<Places>,
    #[serde(default, deserialize_with = "given")]
    groups: Option<Places>,
    #[serde(default, deserialize_with = "given")]
    adds_created: Option<bool>,
    repos: Option<Vec<EditRepo>>,
    #[serde(default, deserialize_with = "given")]
    namespaces: Option<Vec<EditPlace>>,
    expires_days: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditRepo {
    repo_uid: String,
    ceiling: Permission,
    #[serde(default, deserialize_with = "nullable")]
    paths: Option<Option<BTreeSet<String>>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditPlace {
    uid: String,
    ceiling: Permission,
}

/// `items` by uid, or `invalid_parameter` for a uid given twice.
fn ceilings(items: impl IntoIterator<Item = (Uid, Permission)>, twice: &'static str) -> Result<Ceilings, ApiError> {
    let mut ceilings = BTreeMap::new();
    for (uid, ceiling) in items {
        if ceilings.insert(uid, ceiling).is_some() {
            return Err(invalid(twice));
        }
    }
    Ok(ceilings)
}

type Ceilings = BTreeMap<Uid, Permission>;

impl EditBody {
    /// `owner_is_admin` is whether the token's owner is an instance admin.
    ///
    /// # Errors
    ///
    /// `forbidden` for the uid of a repo or a place that isn't one, as for any
    /// the calling token doesn't name, and `invalid_parameter` for one given
    /// twice and for what [`GrantChange::permissions`] refuses.
    fn into_edit(self, token: &PersonalAccessToken, owner_is_admin: bool) -> Result<Edit, ApiError> {
        let unknown = || denied(&TokenRefusal::Reach);
        let change = GrantChange {
            scopes: self.scopes,
            permissions: self.permissions,
            create_in: self.create_in,
            packages_in: self.packages_in,
            groups: self.groups,
            adds_created: self.adds_created,
        };
        let git = ApiGrant::default();
        let mut edit = Edit {
            label: self.label.map(|label| label.trim().to_string()),
            permissions: change.permissions(token.api.as_ref().unwrap_or(&git), owner_is_admin, unknown)?,
            lifetime: self.expires_days.map(Lifetime::Days),
            ..Edit::default()
        };
        if let Some(repos) = self.repos {
            let mut named = Vec::with_capacity(repos.len());
            for repo in repos {
                let uid = parse_uid(&repo.repo_uid).ok_or_else(unknown)?;
                if let Some(paths) = repo.paths {
                    edit.paths.insert(uid.clone(), paths.unwrap_or_default());
                }
                named.push((uid, repo.ceiling));
            }
            edit.repos = Some(ceilings(named, "`repos` names a repo twice")?);
        }
        if let Some(places) = self.namespaces {
            let uids = place_uids(places.iter().map(|place| place.uid.as_str()), unknown)?;
            let named = uids.into_iter().zip(places.iter().map(|place| place.ceiling));
            edit.namespaces = Some(ceilings(named, "`namespaces` names one twice")?);
        }
        Ok(edit)
    }
}

/// The header an answer to a request with `scopes` carries, so that whoever still
/// sends them learns of it while they work (`Warning`, RFC 7234 section 5.5).
const OLDER_NAMES: &str = "299 gitquarry \"`scopes` and its names are read as `permissions` and go away in 0.10.0; \
                           send `permissions`\"";

/// A bearer token says nothing about who sends it, so what it can't do by
/// itself takes the token's owner, who confirms who they are to give more.
fn denied(refused: &TokenRefusal) -> ApiError {
    let hint = match refused {
        TokenRefusal::Itself => {
            "another of your tokens that reaches that far can give it, or you on /_account/pat, confirming who you are"
        }
        TokenRefusal::GitToken => {
            "its owner edits it on /_account/pat, or the operator with `gitquarry token edit`; this token may still \
             revoke it"
        }
        TokenRefusal::Uncovered => {
            "use a token that has every permission, repo, ceiling and path the other has, or its owner edits it on \
             /_account/pat; this token may still revoke it"
        }
        TokenRefusal::OtherOwner => "an instance admin only gives it less access or less time; its owner gives it more",
        TokenRefusal::NoPermission => "use a token with `tokens:write`, or /_account/pat, confirming who you are",
        TokenRefusal::Reach => {
            "use a token that has every permission, repo, ceiling and path the other is to have, or /_account/pat, \
             confirming who you are"
        }
        TokenRefusal::Outlives { .. } => {
            "send an `expires_days` that ends sooner, or give it on /_account/pat, confirming who you are"
        }
        TokenRefusal::PastCut { .. } => "its owner extends it on /_account/pat, confirming who they are",
    };
    ApiError::new(ErrorCode::Forbidden, refused.to_string()).with_hint(hint)
}

fn edit_refused(refused: EditError) -> ApiError {
    match refused {
        EditError::Expired => forbidden(
            "this token has expired, and an expired token can't be edited",
            "create a new token (/_account/pat, or `gitquarry token create` on the server)",
        ),
        EditError::Expiry(
            RenewalError::PastCap { .. }
            | RenewalError::PastCut { .. }
            | RenewalError::PastRenewer { .. }
            | RenewalError::NoCreationTime
            | RenewalError::Expired
            | RenewalError::OwnerNotAdmin
            | RenewalError::Uncovered,
        ) => ApiError::new(ErrorCode::Forbidden, refused.to_string())
            .with_hint("send fewer `expires_days`, or create a new token on /_account/pat"),
        EditError::GitToken
        | EditError::Label(_)
        | EditError::Path(_)
        | EditError::Grant(_)
        | EditError::Expiry(RenewalError::Lifetime(_)) => invalid(refused.to_string()),
    }
}

/// The edit as it ended, or the answer to one that didn't.
fn landed(outcome: EditOutcome) -> Result<Edited, ApiError> {
    match outcome {
        EditOutcome::Edited(edited) => Ok(*edited),
        EditOutcome::Denied(refused) => Err(denied(&refused)),
        // Only what `Widening::Refused` answers, which nothing here asks for.
        EditOutcome::Widens(_) => Err(denied(&TokenRefusal::Reach)),
        EditOutcome::Refused(refused) => Err(edit_refused(refused)),
        EditOutcome::Gone => Err(no_such_token()),
        EditOutcome::Conflict => Err(edit_conflict("token")),
    }
}

/// The token to edit, if the request may edit it at all: the calling one, any
/// of its owner's with `tokens:write`, and anyone's with an instance admin's
/// `admin_tokens:write`.
async fn editable_token(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    uids: &PathUids,
) -> Result<PersonalAccessToken, ApiError> {
    if uids.get("token_uid").as_ref() == Some(&principal.token().uid) {
        return named_token(ctx, uids).await;
    }
    require_any(principal, Subject::Tokens, Subject::AdminTokens, Level::Write)?;
    let token = visible_token(ctx, principal, uids).await?;
    if may(principal, &token, Level::Write) {
        Ok(token)
    } else {
        Err(forbidden(
            "editing a token needs `tokens:write`, and another user's an instance admin's `admin_tokens:write`",
            "the token's owner edits it on /_account/pat",
        ))
    }
}

/// `PATCH /_api/v1/tokens/{token_uid}`: changes one of the owner's own tokens
/// with `tokens:write`, keeping its secret; answers it as it is then. The
/// calling token has to reach all that the other does, even to take from it or
/// rename it, and to give it more, all it is left with, and last as long
/// ([`TokenRefusal`]). It takes from itself with no particular permission, as it may
/// revoke itself. An instance admin takes reach and time with `admin_tokens:write` from
/// anyone's that the calling token covers, and leaves its label to its owner.
pub(in crate::api) async fn edit_token(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let token = editable_token(&ctx, &principal, &uids).await?;
    let own = token.owner_uid == principal.user().uid;
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body = parse::<EditBody>(&body)?;
            let by_older_names = body.scopes.is_some();
            let change = body.into_edit(&token, own && principal.user().is_admin)?;
            if !own && change.label.is_some() {
                return Err(forbidden(
                    "another user's token keeps its label",
                    "leave `label` out: an instance admin only gives it less access or less time",
                ));
            }
            if_match.check(&token_resource(headers, principal, &token).etag()?)?;
            let by = Widening::ByToken(principal.token());
            let edited = match mode {
                Mode::DryRun => landed(
                    pat::preview_edit(ctx, token, &change, by)
                        .await
                        .map_err(|e| ApiError::internal(&e))?,
                )?,
                Mode::Apply => {
                    let guard = caller_guard(ctx, principal, &token.uid);
                    let edit = pat::edit(ctx, &token.owner_uid, token.uid.as_str(), &change, by);
                    let outcome = ctx
                        .while_allowed(guard.as_ref(), edit)
                        .await?
                        .map_err(|e| ApiError::internal(&e))?;
                    let edited = landed(outcome)?;
                    if edited.is_change() {
                        audit::record_token_edit(ctx, principal, &edited).await;
                    }
                    edited
                }
            };
            let mut response = token_resource(headers, principal, &edited.after).tagged(StatusCode::OK)?;
            if by_older_names {
                let warning = HeaderValue::from_static(OLDER_NAMES);
                response.headers_mut().insert(header::WARNING, warning);
            }
            Ok(response)
        })
        .await;
    Ok(response)
}
