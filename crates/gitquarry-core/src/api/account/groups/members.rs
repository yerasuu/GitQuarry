//! `/_api/v1/groups/{group_uid}/members…`: who belongs to a group and at
//! what tier, changed by whoever runs it, as on `/_groups`. A change that
//! would leave the group with no `owner` is `last_owner`, since nobody but
//! an instance admin could run it again.

use super::write::unchanged;
use super::{Found, lookup, not_manager};
use crate::api::account::{PathUids, invalid, require_any, users};
use crate::api::audit;
use crate::api::auth::ApiPrincipal;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::resource::IfMatch;
use crate::api::tokens::permission_name;
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::auth::domain::group as domain;
use crate::auth::entities::{Group, Permission, User};
use crate::auth::token_permissions::{Level, Subject};
use crate::storage::uid::Uid;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use gitquarry_i18n::Locale;
use serde::Deserialize;
use std::sync::Arc;

fn no_such_member() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such member of this group")
        .with_hint("`GET /_api/v1/groups/{group_uid}` lists its members")
}

/// Refuses a change that takes `user_uid` (to `role`, or out when `None`)
/// from the group's last `owner` to anything else.
fn keeps_an_owner(group: &Group, user_uid: &Uid, role: Option<Permission>) -> Result<(), ApiError> {
    let mut members = group.effective_members();
    if members.get(user_uid) != Some(&Permission::Owner) || role == Some(Permission::Owner) {
        return Ok(());
    }
    members.remove(user_uid);
    if members.values().any(|&p| p == Permission::Owner) {
        return Ok(());
    }
    Err(
        ApiError::new(ErrorCode::LastOwner, "this would leave the group without an owner")
            .with_hint("make another member an owner first, then retry"),
    )
}

/// The group, if the request runs it.
async fn managed(ctx: &AppContext, principal: &ApiPrincipal, uids: &PathUids) -> Result<Found, ApiError> {
    require_any(principal, Subject::Groups, Subject::AdminGroups, Level::Write)?;
    let found = lookup(ctx, principal, uids).await?;
    if found.manageable(principal) {
        Ok(found)
    } else {
        Err(not_manager())
    }
}

/// Sets `user`'s tier to `role` in `found`'s group and answers the group.
async fn set_role(
    ctx: &AppContext,
    headers: &HeaderMap,
    principal: &ApiPrincipal,
    found: Found,
    user: &User,
    role: Permission,
    mode: Mode,
) -> Result<Response, ApiError> {
    keeps_an_owner(&found.group, &user.uid, Some(role))?;
    let mut group = found.group.clone();
    match mode {
        Mode::Apply => domain::set_member(ctx, &mut group, &user.username, permission_name(role), Locale::DEFAULT)
            .await
            .map_err(|e| ApiError::internal(&e))?,
        Mode::DryRun => {
            group.members.insert(user.uid.clone(), role);
        }
    }
    let name = group.name.clone();
    let response = super::write::store_group(ctx, headers, principal, found, group, mode).await?;
    if mode == Mode::Apply {
        let detail = Some(format!("{}: {}", user.username, permission_name(role)));
        audit::record_account(ctx, principal, "group.set_member", &name, detail).await;
    }
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddBody {
    /// The user's uid.
    user: String,
    role: Permission,
}

/// `POST /_api/v1/groups/{group_uid}/members` (`{user, role}`): adds the
/// user at `role`, or sets the tier of one already a member. A user the
/// uid doesn't name is `not_found`.
pub(in crate::api) async fn add_member(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let found = managed(&ctx, &principal, &uids).await?;
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body: AddBody = parse(&body)?;
            let user = crate::api::repos::parse_uid(&body.user).ok_or_else(|| {
                invalid("`user` must be a user's uid").with_hint("`GET /_api/v1/users?username=` gives it")
            })?;
            let user = users::by_uid(ctx, &user).await?.ok_or_else(|| {
                ApiError::new(ErrorCode::NotFound, "no such user")
                    .with_hint("`GET /_api/v1/users?username=<name>` finds a user's uid")
            })?;
            set_role(ctx, headers, principal, found, &user, body.role, mode).await
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleBody {
    role: Permission,
}

/// `PATCH /_api/v1/groups/{group_uid}/members/{user_uid}` (`{role}`):
/// changes a member's tier.
pub(in crate::api) async fn update_member(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let found = managed(&ctx, &principal, &uids).await?;
    let user_uid = uids.get("user_uid").ok_or_else(no_such_member)?;
    if !found.group.effective_members().contains_key(&user_uid) {
        return Err(no_such_member());
    }
    let user = users::by_uid(&ctx, &user_uid).await?.ok_or_else(no_such_member)?;
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body: RoleBody = parse(&body)?;
            unchanged(ctx, headers, principal, &found, &if_match).await?;
            set_role(ctx, headers, principal, found, &user, body.role, mode).await
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoFields {}

/// `DELETE /_api/v1/groups/{group_uid}/members/{user_uid}`: drops the
/// member, legacy grants included (`domain::group::remove_member_uid`),
/// and answers the group. Also reaches a member whose user is gone.
pub(in crate::api) async fn remove_member(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let found = managed(&ctx, &principal, &uids).await?;
    let user_uid = uids.get("user_uid").ok_or_else(no_such_member)?;
    if !found.group.effective_members().contains_key(&user_uid) {
        return Err(no_such_member());
    }
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            unchanged(ctx, headers, principal, &found, &if_match).await?;
            keeps_an_owner(&found.group, &user_uid, None)?;
            let mut group = found.group.clone();
            match mode {
                Mode::Apply => domain::remove_member_uid(ctx, &mut group, &user_uid).await,
                Mode::DryRun => domain::drop_member(&mut group, &user_uid),
            }
            let name = group.name.clone();
            let response = super::write::store_group(ctx, headers, principal, found, group, mode).await?;
            if mode == Mode::Apply {
                audit::record_account(ctx, principal, "group.remove_member", &name, Some(user_uid.to_string())).await;
            }
            Ok(response)
        })
        .await;
    Ok(response)
}
