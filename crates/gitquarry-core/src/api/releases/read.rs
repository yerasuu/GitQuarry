use super::{Gate, ReleaseBody, ReleaseSummary, domain_error, tag};
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::{self, Page, PageRequest};
use crate::api::error::{ApiError, ErrorCode};
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::domain::release;
use axum::Json;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use gitquarry_i18n::Locale;
use serde::Serialize;
use std::sync::Arc;

/// `GET /_api/v1/releases/list/{namespace/name}`: one page of the repo's
/// releases, newest first; drafts only for a request that could publish
/// them.
pub(in crate::api) async fn list(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    page: PageRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, path, Permission::Reporter).await?;
    let with_drafts = gate.may_write();
    let resolved = &gate.target.resolved;
    let scope = format!("releases.list:{}:{}:{with_drafts}", principal.token().uid, resolved.uid);
    // `created_at` then tag, the order `release::list` sorts by; neither
    // holds a newline.
    let after = page
        .position(&ctx.cipher, &scope)?
        .map(|p| {
            p.split_once('\n')
                .map(|(created_at, tag)| (created_at.to_string(), tag.to_string()))
                .ok_or_else(|| {
                    ApiError::new(ErrorCode::InvalidCursor, "the cursor is not valid for this listing")
                        .with_hint("pass back `next_cursor` from the previous page unchanged")
                })
        })
        .transpose()?;
    let mut releases = release::list(resolved, with_drafts)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .into_iter()
        .filter(|r| {
            after.as_ref().is_none_or(|(created_at, tag)| {
                r.created_at.as_str() < created_at.as_str()
                    || (r.created_at == *created_at && r.tag.as_str() > tag.as_str())
            })
        })
        .peekable();
    let mut items = Vec::with_capacity(page.limit());
    while items.len() < page.limit()
        && let Some(r) = releases.next()
    {
        items.push(ReleaseSummary::from(r));
    }
    let next_cursor = match (releases.peek(), items.last()) {
        (Some(_), Some(last)) => Some(cursor::seal(
            &ctx.cipher,
            &scope,
            &format!("{}\n{}", last.created_at, last.tag),
        )?),
        _ => None,
    };
    Ok(Json(Page { items, next_cursor }).into_response())
}

#[derive(Debug, Serialize)]
struct ViewBody {
    #[serde(flatten)]
    release: ReleaseBody,
    /// Whether this token may edit or delete the release and its assets.
    can_write: bool,
}

/// `GET /_api/v1/releases/view/{namespace/name}?tag=`: the release with its
/// notes and assets.
pub(in crate::api) async fn view(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
) -> Result<Response, ApiError> {
    let tag = tag(&uri)?;
    let gate = Gate::open(&ctx, &principal, path, Permission::Reporter).await?;
    let release = release::get(&gate.target.resolved, &tag, gate.may_write(), Locale::DEFAULT)
        .await
        .map_err(|e| domain_error(&e))?;
    Ok(Json(ViewBody {
        release: ReleaseBody::new(&gate.target.full_name, release),
        can_write: gate.may_write(),
    })
    .into_response())
}
