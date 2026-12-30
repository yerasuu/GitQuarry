//! What a token did through `/_api/v1`, for the token itself (kb #433).
//!
//! Every write the API records goes through [`record`]: once in the
//! instance-wide trail as the owner's, with the token's uid as
//! `by=token:UID`, which the admin page reads, and once
//! in the token's own trail (`storage::token_audit`), which [`list`] reads.
//! The token's copy holds no address, user agent, detail or other principal,
//! and a repo by uid only, so each read decides again, from the token's
//! access at that moment, which events it may still see. The instance-wide
//! trail is [`super::instance_audit`]'s to answer.

use super::auth::{ApiPrincipal, Area};
use super::cursor::{self, Page, PageRequest};
use super::error::{ApiError, ErrorCode};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::domain::pat::{self, Edited, EditedBy};
use crate::auth::entities::Permission;
use crate::auth::entities::PersonalAccessToken;
use crate::storage::token_audit::{self, TokenEvent};
use crate::storage::uid::Uid;
use crate::storage::{audit, settings};
use axum::Json;
use axum::extract::State;
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;

/// Longer than any action this API records; bounds what `?action=` takes.
const MAX_ACTION_LEN: usize = 64;

/// Records a write this request's token made on `repo_uid`. `target` and
/// `detail` reach only the instance-wide trail.
pub(super) async fn record(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    action: &str,
    repo_uid: &Uid,
    target: &str,
    detail: Option<String>,
) {
    record_event(ctx, principal, action, Some(repo_uid), target, detail).await;
}

/// [`record`] for a write about no repo: a user, a group or a token. The
/// token's own trail holds only the action, so a later read of it learns
/// nothing about the account it named.
pub(super) async fn record_account(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    action: &str,
    target: &str,
    detail: Option<String>,
) {
    record_event(ctx, principal, action, None, target, detail).await;
}

/// A `pat.edit`, whose detail already says which token made it.
pub(super) async fn record_token_edit(ctx: &AppContext, principal: &ApiPrincipal, edited: &Edited) {
    let by = EditedBy::Token(&principal.token().uid);
    pat::record_edited(ctx, &principal.user().username, edited, by).await;
    record_in_token_trail(ctx, principal, "pat.edit", None).await;
}

/// [`record_token_edit`] for a `pat.renew`.
pub(super) async fn record_token_renewal(ctx: &AppContext, principal: &ApiPrincipal, renewed: &Edited) {
    let by = EditedBy::Token(&principal.token().uid);
    pat::record_renewed(ctx, &principal.user().username, renewed, by).await;
    record_in_token_trail(ctx, principal, "pat.renew", None).await;
}

/// A `pat.revoke` of `token`. The calling token revoking itself takes its own
/// trail with it, so only the instance-wide entry is left of that.
pub(super) async fn record_token_revocation(ctx: &AppContext, principal: &ApiPrincipal, token: &PersonalAccessToken) {
    let by = EditedBy::Token(&principal.token().uid);
    pat::record_revoked(ctx, &principal.user().username, token, by).await;
    if token.uid != principal.token().uid {
        record_in_token_trail(ctx, principal, "pat.revoke", None).await;
    }
}

/// The instance-wide entry alone, for a write that leaves the token no trail of
/// its own, or that adds to it by itself.
pub(super) async fn record_in_instance_trail(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    action: &str,
    target: &str,
    detail: Option<String>,
) {
    let detail = audit::by_token(&principal.token().uid, detail);
    audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &principal.user().username,
        action,
        target,
        Some(detail),
    )
    .await;
}

async fn record_event(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    action: &str,
    repo_uid: Option<&Uid>,
    target: &str,
    detail: Option<String>,
) {
    record_in_instance_trail(ctx, principal, action, target, detail).await;
    record_in_token_trail(ctx, principal, action, repo_uid).await;
}

/// The token's own copy alone, for a write whose entry in the instance-wide
/// trail is made elsewhere.
pub(super) async fn record_in_token_trail(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    action: &str,
    repo_uid: Option<&Uid>,
) {
    let event = TokenEvent {
        action: action.to_string(),
        repo_uid: repo_uid.cloned(),
        request_id: principal.request_id().map(str::to_string),
        ..Default::default()
    };
    token_audit::record(ctx.backend().as_ref(), &ctx.cipher, &principal.token().uid, event).await;
}

/// `repo` is the repo's current name, `null` for an event about no repo.
/// `outcome` is always `ok`: only writes that completed are recorded.
#[derive(Serialize)]
struct EventBody {
    at: String,
    action: String,
    repo: Option<String>,
    request_id: Option<String>,
    outcome: &'static str,
}

pub(super) struct Filters {
    /// Unix seconds.
    pub since: Option<u64>,
    pub action: Option<String>,
}

fn invalid(message: &'static str, hint: &'static str) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, message).with_hint(hint)
}

/// `?since=` and `?action=`, checked at the edge; empty is absent.
pub(super) fn filters(query: Option<&str>) -> Result<Filters, ApiError> {
    let mut filters = Filters {
        since: None,
        action: None,
    };
    for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "since" if !value.is_empty() => {
                let secs = gitquarry_forge_clients::stamp::to_unix(&value)
                    .and_then(|s| u64::try_from(s).ok())
                    .ok_or_else(|| {
                        invalid(
                            "`since` must be an RFC 3339 timestamp",
                            "pass a time such as `2026-01-31T09:00:00Z`",
                        )
                    })?;
                filters.since = Some(secs);
            }
            "action" if !value.is_empty() => {
                let slug = value.len() <= MAX_ACTION_LEN
                    && value.bytes().all(|b| b.is_ascii_lowercase() || b == b'.' || b == b'_');
                if !slug {
                    return Err(invalid(
                        "`action` must be an action name",
                        "pass one such as `repo.create`, as the events list it",
                    ));
                }
                filters.action = Some(value.into_owned());
            }
            _ => {}
        }
    }
    Ok(filters)
}

/// The current name of `repo_uid` if this request may still see events
/// about it, `None` otherwise. A repo the token names or has a place holding needs `reporter` from
/// the token and its owner both, as any read does. A repo the token made
/// but has not added is seen at its owner's permission capped by the
/// token's repo scopes, the cap its create or fork ran under, except by a
/// token confined to paths anywhere, which sees only the repos it names.
async fn visible_repo(ctx: &AppContext, principal: &ApiPrincipal, repo_uid: &Uid) -> Result<Option<String>, ApiError> {
    let backend = ctx.backend();
    let Some((config, _etag)) = settings::find_repo_config(backend.as_ref(), repo_uid.as_str(), &ctx.cipher)
        .await
        .map_err(|e| ApiError::internal(&e))?
    else {
        return Ok(None);
    };
    if config.deleted_at.is_some() || config.full_name.is_empty() {
        return Ok(None);
    }
    let token = principal.token();
    let confined = token.api.as_ref().is_some_and(|grant| !grant.paths.is_empty());
    let place = access::token_place_ceiling(backend.as_ref(), &ctx.cipher, token, repo_uid)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let permission = if token.scopes.contains_key(repo_uid) || place.is_some() {
        principal
            .permission_on(ctx, Area::Repo, repo_uid, &config.full_name)
            .await
            .map_err(|e| ApiError::internal(&e))?
    } else if confined
        || pat::created_paths(ctx, &token.uid, repo_uid)
            .await
            .map_err(|e| ApiError::internal(&e))?
            .is_none()
    {
        None
    } else {
        access::effective_permission_for_user(backend.as_ref(), &ctx.cipher, principal.user(), &config.full_name)
            .await
            .map_err(|e| ApiError::internal(&e))?
            .zip(principal.scope_ceiling(Area::Repo))
            .map(|(owner, scope)| owner.min(scope))
    };
    Ok((permission >= Some(Permission::Reporter)).then_some(config.full_name))
}

/// `GET /_api/v1/tokens/self/audit[?since=&action=]`: one page of the events
/// the bearer token's own writes caused, newest first, optionally only
/// those at or after `since` or of one `action`. Needs no scope, as
/// `whoami` doesn't: it tells a token only what it did itself. Events about
/// a repo the token may no longer read are left out, so a page can hold
/// fewer than `limit` items and still have a `next_cursor`.
pub(super) async fn list(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    page: PageRequest,
    uri: Uri,
) -> Result<Response, ApiError> {
    let filters = filters(uri.query())?;
    let token = principal.token();
    // Bound to the token and the filters, so a cursor can't resume another
    // token's trail or the same one under other filters.
    let scope = format!(
        "tokens.audit:{}:{}:{}",
        token.uid,
        filters.since.unwrap_or_default(),
        filters.action.as_deref().unwrap_or_default()
    );
    let after = page.position(&ctx.cipher, &scope)?;
    let backend = ctx.backend();
    let (names, mut next) = token_audit::page_names(backend.as_ref(), &token.uid, after.as_deref(), page.limit())
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let cutoff = filters.since.map(|secs| secs.saturating_mul(1000));
    let in_range = names
        .iter()
        .take_while(|name| cutoff.is_none_or(|c| token_audit::recorded_millis(name).is_some_and(|at| at >= c)))
        .count();
    if in_range < names.len() {
        next = None;
    }
    let events = futures::future::join_all(
        names[..in_range]
            .iter()
            .map(|name| token_audit::get(backend.as_ref(), &ctx.cipher, &token.uid, name)),
    )
    .await;

    let mut repos: HashMap<Uid, Option<String>> = HashMap::new();
    let mut items = Vec::with_capacity(in_range);
    for event in events {
        let Some(event) = event.map_err(|e| ApiError::internal(&e))? else {
            continue;
        };
        if filters.action.as_ref().is_some_and(|action| *action != event.action) {
            continue;
        }
        let repo = match event.repo_uid {
            Some(repo_uid) => {
                let name = match repos.get(&repo_uid) {
                    Some(name) => name.clone(),
                    None => {
                        let name = visible_repo(&ctx, &principal, &repo_uid).await?;
                        repos.insert(repo_uid, name.clone());
                        name
                    }
                };
                let Some(name) = name else {
                    continue;
                };
                Some(name)
            }
            None => None,
        };
        items.push(EventBody {
            at: event.at,
            action: event.action,
            repo,
            request_id: event.request_id,
            outcome: "ok",
        });
    }
    let next_cursor = next.map(|name| cursor::seal(&ctx.cipher, &scope, &name)).transpose()?;
    Ok(Json(Page { items, next_cursor }).into_response())
}
