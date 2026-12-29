use super::{Found, Names, by_name, by_uid, group_resource, lookup, not_manager, path};
use crate::api::account::{PathUids, edit_conflict, forbidden, invalid, nullable, require_any};
use crate::api::audit;
use crate::api::auth::ApiPrincipal;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::parse_uid;
use crate::api::resource::IfMatch;
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::domain::group as domain;
use crate::auth::entities::{Group, Permission};
use crate::auth::token_permissions::{Level, Subject};
use crate::storage::{Cas, settings};
use crate::validate;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_i18n::Locale;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;

fn description(raw: Option<&str>) -> Result<Option<Option<String>>, ApiError> {
    raw.map(|d| validate::validate_repo_description(d).map_err(|e| invalid(format!("`description`: {e}"))))
        .transpose()
}

fn taken(name: &str) -> ApiError {
    ApiError::new(
        ErrorCode::AlreadyExists,
        format!("`{name}` is already a user, a group or a repo"),
    )
    .with_hint("pick another `name`")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    /// One path segment; the group's path is the parent's plus this.
    name: String,
    description: Option<String>,
    /// The parent group's uid; a top-level group when absent.
    parent: Option<String>,
}

/// `POST /_api/v1/groups`: a group, its creator its first `owner`, as
/// `/_groups` makes one. A top-level group is for an instance admin with
/// `admin:write`; a subgroup for whoever runs the parent. A parent the
/// request can't see is `not_found`.
pub(in crate::api) async fn create_group(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    require_any(&principal, Subject::Groups, Subject::AdminGroups, Level::Write)?;
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body: CreateBody = parse(&body)?;
            let parent = match body.parent.as_deref() {
                Some(raw) => {
                    let parent = by_uid(ctx, principal, parse_uid(raw)).await?;
                    if !parent.manageable(principal) {
                        return Err(not_manager());
                    }
                    Some(parent)
                }
                None if principal.may(Subject::AdminGroups, Level::Write) => None,
                None => {
                    return Err(forbidden(
                        "creating a top-level group is for instance admins",
                        "name a `parent` group you own, or use an admin's token with `admin:write`",
                    ));
                }
            };
            let parent_group = parent.as_ref().map(|found| &found.group);
            let name = domain::full_name(&body.name, parent_group, Locale::DEFAULT)
                .map_err(|e| invalid(format!("`name`: {e}")))?;
            let description = description(body.description.as_deref())?.flatten();
            let me = principal.user().uid.clone();
            if mode == Mode::DryRun {
                let backend = ctx.backend();
                let reserved = access::namespace_reserved(backend.as_ref(), &ctx.cipher, &name)
                    .await
                    .map_err(|e| ApiError::internal(&e))?;
                let repo = settings::repo_name_claim(backend.as_ref(), &ctx.cipher, &name)
                    .await
                    .map_err(|e| ApiError::internal(&e))?;
                if reserved || repo.is_some() {
                    return Err(taken(&name));
                }
                let preview = Group {
                    name,
                    description,
                    members: BTreeMap::from([(me, Permission::Owner)]),
                    parent: parent_group.map(|p| p.uid.clone()),
                    ..Group::default()
                };
                let mut chain = parent.map(|found| found.chain).unwrap_or_default();
                chain.push(preview.clone());
                let mut names = Names::default();
                let answer = group_resource(ctx, headers, principal, &preview, &chain, None, &mut names).await?;
                return Ok(Json(answer).into_response());
            }
            let _ = domain::create(ctx, &body.name, description, me, parent_group, Locale::DEFAULT)
                .await
                .map_err(|e| ApiError::internal(&e))?
                .ok_or_else(|| taken(&name))?;
            let created = by_name(ctx, principal, &name).await?.ok_or_else(|| taken(&name))?;
            audit::record_account(ctx, principal, "group.add_group", &name, None).await;
            let answer = created.resource(ctx, headers, principal).await?;
            Ok((
                StatusCode::CREATED,
                [(
                    header::LOCATION,
                    format!("{}{}", crate::api::PREFIX, path(&created.group.uid)),
                )],
                Json(answer),
            )
                .into_response())
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    /// `""` clears it.
    description: Option<String>,
    #[serde(default, deserialize_with = "nullable")]
    storage_quota_bytes: Option<Option<u64>>,
}

/// Writes `group` over the version `found` read, and answers it.
pub(super) async fn store_group(
    ctx: &AppContext,
    headers: &HeaderMap,
    principal: &ApiPrincipal,
    found: Found,
    group: Group,
    mode: Mode,
) -> Result<Response, ApiError> {
    if mode == Mode::Apply
        && access::put_group(ctx.backend().as_ref(), &ctx.cipher, &group, found.etag.as_deref())
            .await
            .map_err(|e| ApiError::internal(&e))?
            == Cas::Conflict
    {
        return Err(edit_conflict("group"));
    }
    let mut chain = found.chain;
    if let Some(own) = chain.last_mut() {
        own.clone_from(&group);
    }
    let after = Found {
        group,
        etag: None,
        chain,
    };
    let answer = after.resource(ctx, headers, principal).await?;
    match mode {
        Mode::Apply => answer.tagged(StatusCode::OK),
        Mode::DryRun => Ok(Json(answer).into_response()),
    }
}

/// Checks `If-Match` against `found` as this request would answer it.
pub(super) async fn unchanged(
    ctx: &AppContext,
    headers: &HeaderMap,
    principal: &ApiPrincipal,
    found: &Found,
    if_match: &IfMatch,
) -> Result<(), ApiError> {
    if if_match.is_given() {
        if_match.check(&found.resource(ctx, headers, principal).await?.etag()?)?;
    }
    Ok(())
}

/// `PATCH /_api/v1/groups/{group_uid}`: `description` for whoever runs the
/// group, `storage_quota_bytes` (`null` clears it) for an instance admin
/// with `admin:write` only, so an owner can't raise the allowance an admin
/// set for them.
pub(in crate::api) async fn update_group(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    require_any(&principal, Subject::Groups, Subject::AdminGroups, Level::Write)?;
    let found = lookup(&ctx, &principal, &uids).await?;
    if !found.manageable(&principal) {
        return Err(not_manager());
    }
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body: UpdateBody = parse(&body)?;
            if body.storage_quota_bytes.is_some() && !principal.may(Subject::AdminGroups, Level::Write) {
                return Err(forbidden(
                    "a group's storage quota is set by instance admins",
                    "use an admin's token with `admin:write`",
                ));
            }
            unchanged(ctx, headers, principal, &found, &if_match).await?;
            let mut group = found.group.clone();
            let name = group.name.clone();
            let new_description = description(body.description.as_deref())?;
            let describes = new_description.is_some();
            if let Some(description) = new_description {
                domain::set_description(&mut group, description);
            }
            if let Some(quota) = body.storage_quota_bytes {
                domain::set_storage_quota(&mut group, quota);
            }
            let response = store_group(ctx, headers, principal, found, group, mode).await?;
            if mode == Mode::Apply {
                if describes {
                    audit::record_account(ctx, principal, "group.set_description", &name, None).await;
                }
                if let Some(quota) = body.storage_quota_bytes {
                    let detail = Some(quota.map_or_else(|| "unlimited".to_string(), |bytes| bytes.to_string()));
                    audit::record_account(ctx, principal, "group.set_storage_quota", &name, detail).await;
                }
            }
            Ok(response)
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoFields {}

/// `DELETE /_api/v1/groups/{group_uid}`: deletes the group as `/_groups`
/// does (`domain::group::delete`), for an instance admin with
/// `admin:write`, and answers it as it was. A group with subgroups is
/// `invalid_state`: those go first. Its repos are left where they are, as
/// the web UI leaves them.
pub(in crate::api) async fn delete_group(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    require_any(&principal, Subject::Groups, Subject::AdminGroups, Level::Write)?;
    let found = lookup(&ctx, &principal, &uids).await?;
    if !principal.may(Subject::AdminGroups, Level::Write) {
        return Err(forbidden(
            "deleting a group is for instance admins",
            "use an admin's token with `admin:write`",
        ));
    }
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            let answer = found.resource(ctx, headers, principal).await?;
            if_match.check(&answer.etag()?)?;
            let children = access::list_child_groups(ctx.backend().as_ref(), &ctx.cipher, &found.group.uid)
                .await
                .map_err(|e| ApiError::internal(&e))?;
            if !children.is_empty() {
                return Err(ApiError::new(
                    ErrorCode::InvalidState,
                    format!("the group still has {} subgroups", children.len()),
                )
                .with_hint("delete its subgroups first"));
            }
            if mode == Mode::Apply {
                domain::delete(ctx, &found.group.name, Locale::DEFAULT)
                    .await
                    .map_err(|e| ApiError::internal(&e))?;
                audit::record_account(ctx, principal, "group.delete_group", &found.group.name, None).await;
            }
            Ok(Json(answer).into_response())
        })
        .await;
    Ok(response)
}
