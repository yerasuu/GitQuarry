use super::{Gate, ReleaseBody, ReleaseSummary, ReleaseTag, domain_error};
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::{self, Page, PageRequest};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::RepoUid;
use crate::api::resource::{Operation, Resource};
use crate::app::AppContext;
use crate::domain::release;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use gitquarry_i18n::Locale;
use std::sync::Arc;

/// `GET /_api/v1/repos/{uid}/releases`: one page of the repo's releases,
/// newest first; drafts only for a request that could publish them.
pub(in crate::api) async fn list(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    page: PageRequest,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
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
    let mut last = None;
    while items.len() < page.limit()
        && let Some(r) = releases.next()
    {
        last = Some(format!("{}\n{}", r.created_at, r.tag));
        let summary = ReleaseSummary {
            asset_count: r.assets.len(),
            title: r.title,
            draft: r.is_draft,
            prerelease: r.is_prerelease,
            created_by: r.created_by,
            tag: r.tag.clone(),
        };
        items.push(gate.resource(&headers, Some(&r.tag), r.created_at, summary));
    }
    let next_cursor = match (releases.peek(), last) {
        (Some(_), Some(last)) => Some(cursor::seal(&ctx.cipher, &scope, &last)?),
        _ => None,
    };
    Ok(Json(Page { items, next_cursor }).into_response())
}

/// `GET /_api/v1/repos/{uid}/releases/{tag}`: the release with its notes
/// and assets, with an `ETag` that `If-Match` on its writes takes back.
pub(in crate::api) async fn view(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    tag: ReleaseTag,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    let tag = tag.get()?;
    view_resource(&gate, &tag, &headers).await?.tagged(StatusCode::OK)
}

/// The release of `tag` as its `GET` answers it, so a write's `If-Match`
/// compares against the very body, and so the tag, a `GET` gives.
///
/// # Errors
///
/// `not_found` for a tag with no release this request can see, `internal`
/// on storage failures.
pub(super) async fn view_resource(
    gate: &Gate,
    tag: &str,
    headers: &HeaderMap,
) -> Result<Resource<ReleaseBody>, ApiError> {
    let release = release::get(&gate.target.resolved, tag, gate.may_write(), Locale::DEFAULT)
        .await
        .map_err(|e| domain_error(&e))?;
    Ok(gate.answer(headers, release))
}
