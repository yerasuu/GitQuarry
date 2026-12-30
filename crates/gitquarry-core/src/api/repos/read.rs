use super::{RepoUid, default_branch, repo, repo_resource};
use crate::api::PREFIX;
use crate::api::auth::{ApiPrincipal, Area};
use crate::api::cursor::{self, Page, PageRequest};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::resource::Operation;
use crate::app::AppContext;
use crate::auth::domain::pat;
use crate::auth::entities::Permission;
use crate::domain::repo_lookup::{Asker, Named, RepoLookup};
use crate::storage::settings;
use crate::storage::uid::Uid;
use crate::validate;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::ops::Bound;
use std::sync::Arc;

/// `?namespace=` and `?full_name=`, checked at the edge; empty or absent
/// filters nothing.
#[derive(Default)]
struct Filter {
    namespace: Option<String>,
    full_name: Option<String>,
}

fn filter(query: Option<&str>) -> Result<Filter, ApiError> {
    let mut filter = Filter::default();
    for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        let (slot, hint) = match key.as_ref() {
            "namespace" => (
                &mut filter.namespace,
                "pass a username or group path such as `alice` or `team/sub`",
            ),
            "full_name" => (&mut filter.full_name, "pass the repo's name as `namespace/name`"),
            _ => continue,
        };
        *slot = if value.is_empty() {
            None
        } else {
            let clean = validate::sanitize_path(&value)
                .map_err(|e| ApiError::new(ErrorCode::InvalidParameter, format!("`{key}`: {e}")).with_hint(hint))?;
            Some(clean)
        };
    }
    Ok(filter)
}

/// `GET /_api/v1/repos[?namespace=][&full_name=]`: one page of the repos
/// the token names, or that are in a place of its, that it may read, in uid
/// order, optionally only those directly under one namespace, or only the one called `full_name`, which
/// is how a client finds a name's uid. Repos gone, soft-deleted or no longer
/// readable are left out, so a page can hold fewer than `limit` items and
/// still have a `next_cursor`, and a `full_name` the token can't read gives
/// an empty page, as a missing one does. One the repo had before a move is
/// answered by [`moved_to`].
pub(in crate::api) async fn list(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    page: PageRequest,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, ApiError> {
    let filter = filter(uri.query())?;
    let token = principal.token();
    // Bound to the token and the filters, so a cursor can't resume another
    // token's listing or the same one under different filters.
    let scope = format!(
        "repos.list:{}:{}:{}",
        token.uid,
        filter.namespace.as_deref().unwrap_or_default(),
        filter.full_name.as_deref().unwrap_or_default()
    );
    let after = page.position(&ctx.cipher, &scope)?.map(Uid::from);
    let lower = after.as_ref().map_or(Bound::Unbounded, Bound::Excluded);
    if let Some(full_name) = &filter.full_name {
        return named(
            &ctx,
            &principal,
            full_name,
            &filter,
            after.as_ref(),
            &headers,
            uri.query(),
        )
        .await;
    }
    let backend = ctx.backend();
    let mut items = Vec::new();
    let mut last = None;
    let mut more = false;
    let candidates = pat::candidate_repos(&ctx, token)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    for repo_uid in candidates.range((lower, Bound::Unbounded)) {
        if items.len() == page.limit() {
            more = true;
            break;
        }
        last = Some(repo_uid);
        let Some((config, _etag)) = settings::find_repo_config(backend.as_ref(), repo_uid.as_str(), &ctx.cipher)
            .await
            .map_err(|e| ApiError::internal(&e))?
        else {
            continue;
        };
        if config.deleted_at.is_some() || config.full_name.is_empty() {
            continue;
        }
        if let Some(ns) = &filter.namespace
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
        let branch = default_branch(&remote).await?;
        items.push(repo_resource(
            &ctx,
            &headers,
            Some(repo_uid),
            &config.full_name,
            &config,
            branch,
            (&principal, permission),
        ));
    }
    let next_cursor = match (more, last) {
        (true, Some(last)) => Some(cursor::seal(&ctx.cipher, &scope, last.as_str())?),
        _ => None,
    };
    Ok(Json(Page { items, next_cursor }).into_response())
}

/// The page of [`list`] with only the repo called `full_name`, if the token may read
/// it, or the 301 to the same lookup, `query`, of the name it has now.
///
/// A name of a repo it may not read, being public not enough, gets the empty page of a
/// name nobody ever had, after the same reads ([`RepoLookup::refuse`]).
async fn named(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    full_name: &str,
    filter: &Filter,
    after: Option<&Uid>,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<Response, ApiError> {
    let internal = |e: anyhow::Error| ApiError::internal(&e);
    let mut page = Page {
        items: Vec::new(),
        next_cursor: None,
    };
    let (mut lookup, named) = RepoLookup::find(ctx, full_name).await.map_err(internal)?;
    let found = match &named {
        Named::Repo(repo) if repo.config.deleted_at.is_none() && !repo.config.full_name.is_empty() => Some(repo),
        Named::Former(repo) => Some(repo),
        Named::Repo(_) | Named::Nothing => None,
    };
    if let Some(repo) = found {
        let uid = &repo.resolved.uid;
        let permission = principal.permission_by_config(ctx, Area::Repo, uid, &repo.config);
        let permission = lookup.judge(repo, permission).await.map_err(internal)?;
        let is_readable = permission >= Some(Permission::Reporter);
        if is_readable && matches!(named, Named::Repo(_)) {
            let namespace = repo.full_name.rsplit_once('/').map(|(namespace, _slug)| namespace);
            let is_asked = filter.namespace.is_none() || filter.namespace.as_deref() == namespace;
            if is_asked && after.is_none_or(|after| uid > after) {
                let branch = default_branch(&repo.resolved.remote).await?;
                page.items.push(repo_resource(
                    ctx,
                    headers,
                    Some(uid),
                    &repo.full_name,
                    &repo.config,
                    branch,
                    (principal, permission),
                ));
            }
            return Ok(Json(page).into_response());
        }
        if is_readable && lookup.still_leads(repo).await.map_err(internal)? {
            return Ok(moved_to(&repo.full_name, query));
        }
    }
    // Only a token that names the repo knows of it, whatever its owner sees.
    let asker = match lookup.holder() {
        Some(uid) if principal.token().scopes.contains_key(uid) => Asker::User(principal.user()),
        _ => Asker::Refused,
    };
    lookup.refuse(asker).await.map_err(internal)?;
    Ok(Json(page).into_response())
}

/// The 301 to the lookup of `full_name`, with the rest of `query`.
fn moved_to(full_name: &str, query: Option<&str>) -> Response {
    let kept = form_urlencoded::parse(query.unwrap_or_default().as_bytes()).filter(|(key, _)| key != "full_name");
    let query = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(kept)
        .append_pair("full_name", full_name)
        .finish();
    // The body is for a client that follows no redirect, and for a batch,
    // whose entries are JSON.
    (
        StatusCode::MOVED_PERMANENTLY,
        // A stored 301 would outlive the former name's reuse.
        [
            (header::LOCATION, format!("{PREFIX}/repos?{query}")),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        Json(RepoMoved {
            full_name: full_name.to_string(),
        }),
    )
        .into_response()
}

/// The body of a [`moved_to`] redirect.
#[derive(Serialize)]
struct RepoMoved {
    full_name: String,
}

/// `GET /_api/v1/repos/{uid}`: the repo, if the token may read it, with an
/// `ETag` that `If-Match` on its `PATCH` takes back.
pub(in crate::api) async fn view(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let (target, permission) = repo(&ctx, &principal, Area::Repo, uid, Operation::Read).await?;
    target
        .resource(&principal, &ctx, &headers, permission)
        .await?
        .tagged(StatusCode::OK)
}
