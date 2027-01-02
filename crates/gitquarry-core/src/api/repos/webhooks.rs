//! `/_api/v1/repos/{uid}/webhooks…` (kb #1371): listing a repo's webhooks and
//! deleting them, nothing else. A webhook sends out what happens in the repo for as
//! long as it is there, so making one, changing where it goes, its secret and a
//! redelivery are left to the settings page, which confirms who asks.
//!
//! They need `webhooks:read` or `webhooks:write`, which no older token has, and
//! `Maintainer` from the token and its owner both, as that page does. Of the
//! destination only the host is told: the path and the query often are a credential.
//! As on the page, an archived repo's webhooks are deleted too.

use super::{RepoUid, Target, maintained};
use crate::api::audit;
use crate::api::auth::{ApiPrincipal, Area};
use crate::api::cursor::{self, Page, PageRequest};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::releases::capture;
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::{AppContext, REQUEST_BACKEND};
use crate::auth::entities::Permission;
use crate::auth::token_permissions::{Level, Subject};
use crate::domain::webhook::{self, WebhookError};
use crate::webhooks::{Webhook, WebhookEvent, WebhookId};
use axum::Json;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use gitquarry_wire::without_contents;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::convert::Infallible;
use std::sync::Arc;

const COPY_KEPT: &str = "299 gitquarry \"the webhook is deleted, but the bucket still keeps a sealed copy of it; \
                         an operator removes it with gitquarry fsck --archived-credentials\"";

#[derive(Serialize)]
struct WebhookBody {
    id: WebhookId,
    host: String,
    events: BTreeSet<WebhookEvent>,
    active: bool,
    created_by: String,
    created_at: String,
    updated_at: String,
    /// Deliveries failed in a row since the last that didn't.
    consecutive_failures: u32,
    disabled_reason: Option<String>,
}

impl From<Webhook> for WebhookBody {
    fn from(hook: Webhook) -> Self {
        WebhookBody {
            host: hook.host().to_string(),
            id: hook.id,
            events: hook.events,
            active: hook.active,
            created_by: hook.created_by,
            created_at: hook.created_at,
            updated_at: hook.updated_at,
            consecutive_failures: hook.consecutive_failures,
            disabled_reason: hook.disabled_reason,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoFields {}

/// The id in the path, `None` for what can't be one. Never a rejection: the
/// handler answers it as a missing webhook, once it has asked for the repo.
pub(in crate::api) struct HookId(Option<WebhookId>);

impl<S: Send + Sync> FromRequestParts<S> for HookId {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let raw = capture(parts, state, "webhook_id").await;
        Ok(HookId(raw.and_then(|raw| raw.parse().ok())))
    }
}

fn no_such_webhook() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such webhook in this repo")
        .with_hint("`GET /_api/v1/repos/{uid}/webhooks` lists them")
}

fn refused(error: WebhookError) -> ApiError {
    match error {
        WebhookError::NotFound => no_such_webhook(),
        WebhookError::Storage(e) => ApiError::internal(&e),
        other => ApiError::internal(&anyhow::Error::new(other)),
    }
}

async fn open(ctx: &AppContext, principal: &ApiPrincipal, uid: RepoUid, level: Level) -> Result<Target, ApiError> {
    let about = (Area::Webhooks as fn(Level) -> Area, Subject::Webhooks);
    maintained(ctx, principal, uid, about, level, "a repo's webhooks tell of").await
}

/// Where `hook` is in the listing, oldest first.
fn position(hook: &Webhook) -> String {
    format!("{} {}", hook.created_at, hook.id)
}

/// `GET /_api/v1/repos/{uid}/webhooks`: oldest first, never a secret.
pub(in crate::api) async fn list(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    page: PageRequest,
) -> Result<Response, ApiError> {
    let target = open(&ctx, &principal, uid, Level::Read).await?;
    let repo = &target.resolved.uid;
    let scope = format!("repos.webhooks:{}:{repo}", principal.token().uid);
    let after = page.position(&ctx.cipher, &scope)?;
    let mut hooks = webhook::list(&ctx, repo).await.map_err(refused)?;
    hooks.retain(|hook| after.as_ref().is_none_or(|after| position(hook) > *after));
    let has_more = hooks.len() > page.limit();
    hooks.truncate(page.limit());
    let next_cursor = match hooks.last() {
        Some(last) if has_more => Some(cursor::seal(&ctx.cipher, &scope, &position(last))?),
        _ => None,
    };
    let items: Vec<_> = hooks.into_iter().map(WebhookBody::from).collect();
    Ok(Json(Page { items, next_cursor }).into_response())
}

async fn delete_one(
    ctx: &Arc<AppContext>,
    principal: &ApiPrincipal,
    target: &Target,
    id: Option<WebhookId>,
    mode: Mode,
) -> Result<Response, ApiError> {
    let id = id.ok_or_else(no_such_webhook)?;
    let repo = &target.resolved.uid;
    if mode == Mode::DryRun {
        let found = REQUEST_BACKEND.scope(ctx.latest_backend(), webhook::get(ctx, repo, &id));
        return Ok(Json(WebhookBody::from(found.await.map_err(refused)?)).into_response());
    }
    let guard = principal.settings_guard(ctx, Area::Webhooks(Level::Write), repo, Permission::Maintainer);
    let (hook, copy_kept) = match ctx.while_allowed(Some(&guard), webhook::delete(ctx, repo, &id)).await? {
        Ok(hook) => (hook, false),
        Err(WebhookError::ArchivedCopyKept { webhook, error }) => {
            tracing::warn!(
                target: "gitquarry::api",
                error = %without_contents(&error),
                "archived copy of a deleted webhook not purged"
            );
            (*webhook, true)
        }
        Err(e) => return Err(refused(e)),
    };
    let detail = Some(hook.audit_detail());
    audit::record(ctx, principal, "webhook.delete", repo, &target.full_name, detail).await;
    let mut response = Json(WebhookBody::from(hook)).into_response();
    if copy_kept {
        response
            .headers_mut()
            .insert(header::WARNING, HeaderValue::from_static(COPY_KEPT));
    }
    Ok(response)
}

/// `DELETE /_api/v1/repos/{uid}/webhooks/{webhook_id}`: answers the webhook as it
/// was. What is waiting to be delivered to it goes too.
pub(in crate::api) async fn delete(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    HookId(id): HookId,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let target = open(&ctx, &principal, uid, Level::Write).await?;
    let shutdown = ctx.shutdown.clone();
    // To its end even if the client leaves: cut after the write, it would skip
    // the audit entry.
    shutdown
        .run_to_end(async move {
            let (ctx, principal, target) = (&ctx, &principal, &target);
            write
                .run(ctx, principal, |mode, body| async move {
                    let NoFields {} = parse(&body)?;
                    delete_one(ctx, principal, target, id, mode).await
                })
                .await
        })
        .await
        .map_err(|e| ApiError::internal(&e))
}
