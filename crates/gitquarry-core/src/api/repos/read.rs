use super::{Facts, RepoBody, default_branch, target};
use crate::api::auth::{ApiPrincipal, Area};
use crate::api::cursor::{self, Page, PageRequest};
use crate::api::error::{ApiError, ErrorCode};
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::storage::settings;
use crate::storage::uid::Uid;
use crate::validate;
use axum::Json;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Uri};
use axum::response::{IntoResponse, Response};
use std::ops::Bound;
use std::sync::Arc;

/// `?namespace=`, checked at the edge; empty or absent lists every
/// namespace.
fn namespace_filter(query: Option<&str>) -> Result<Option<String>, ApiError> {
    let mut namespace = None;
    for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        if key == "namespace" {
            namespace = if value.is_empty() {
                None
            } else {
                let clean = validate::sanitize_path(&value).map_err(|e| {
                    ApiError::new(ErrorCode::InvalidParameter, format!("`namespace`: {e}"))
                        .with_hint("pass a username or group path such as `alice` or `team/sub`")
                })?;
                Some(clean)
            };
        }
    }
    Ok(namespace)
}

/// `GET /_api/v1/repos[?namespace=]`: one page of the repos the token
/// names that it may read, in uid order, optionally only those directly
/// under one namespace. Repos gone, soft-deleted or no longer readable are
/// left out, so a page can hold fewer than `limit` items and still have a
/// `next_cursor`.
pub(in crate::api) async fn list(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    page: PageRequest,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, ApiError> {
    let namespace = namespace_filter(uri.query())?;
    let token = principal.token();
    // Bound to the token and the filter, so a cursor can't resume another
    // token's listing or the same one under a different namespace.
    let scope = format!("repos.list:{}:{}", token.uid, namespace.as_deref().unwrap_or_default());
    let after = page.position(&ctx.cipher, &scope)?.map(Uid::from);
    let lower = after.as_ref().map_or(Bound::Unbounded, Bound::Excluded);

    let backend = ctx.backend();
    let mut items = Vec::with_capacity(page.limit().min(token.scopes.len()));
    let mut last = None;
    let mut more = false;
    for repo_uid in token.scopes.range((lower, Bound::Unbounded)).map(|(uid, _)| uid) {
        if items.len() == page.limit() {
            more = true;
            break;
        }
        last = Some(repo_uid);
        let (config, _) = settings::get_repo_config(backend.as_ref(), repo_uid.as_str(), &ctx.cipher)
            .await
            .map_err(|e| ApiError::internal(&e))?;
        if config.deleted_at.is_some() || config.full_name.is_empty() {
            continue;
        }
        if let Some(ns) = &namespace
            && config.full_name.rsplit_once('/').map(|(n, _)| n) != Some(ns.as_str())
        {
            continue;
        }
        let permission = principal
            .permission_on(&ctx, Area::Repo, repo_uid, &config.full_name)
            .await
            .map_err(|e| ApiError::internal(&e))?;
        if permission < Some(Permission::Reporter) {
            continue;
        }
        let remote = ctx.remote_for_uid(repo_uid);
        let facts = Facts {
            uid: Some(repo_uid.clone()),
            default_branch: default_branch(&remote).await?,
            permission,
        };
        let full_name = config.full_name.clone();
        items.push(RepoBody::new(&ctx, &headers, &full_name, config, facts));
    }
    let next_cursor = match (more, last) {
        (true, Some(last)) => Some(cursor::seal(&ctx.cipher, &scope, last.as_str())?),
        _ => None,
    };
    Ok(Json(Page { items, next_cursor }).into_response())
}

/// `GET /_api/v1/repos/{namespace/name}`: the repo, if the token may read
/// it.
pub(in crate::api) async fn view(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let target = target(&ctx, path).await?;
    let permission = principal
        .require(
            &ctx,
            Area::Repo,
            &target.resolved.uid,
            &target.full_name,
            Permission::Reporter,
        )
        .await?;
    let facts = Facts {
        uid: Some(target.resolved.uid.clone()),
        default_branch: default_branch(&target.resolved.remote).await?,
        permission: Some(permission),
    };
    Ok(Json(RepoBody::new(&ctx, &headers, &target.full_name, target.config, facts)).into_response())
}
