//! `/_api/v1/groups/{group_uid}/members…`: who belongs to a group and at
//! what tier, changed by its owners' tokens up to [`HIGHEST`]. Whoever holds a
//! leaked token could otherwise make themselves an owner and stay one once it
//! is revoked, so the tiers above, and members of a group its admin doesn't
//! own, are left to `/_groups`, which confirms who asks. That also keeps every
//! group an owner.

use super::write::{Change, store_group, unchanged};
use super::{Found, lookup};
use crate::api::account::{PathUids, forbidden, invalid, require_any, users};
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

/// The highest tier a token gives, and the highest of a member it changes or
/// removes.
const HIGHEST: Permission = Permission::Developer;

/// Refuses to change `user_uid`, whose tier in `group` is above [`HIGHEST`].
fn within_reach(group: &Group, user_uid: &Uid) -> Result<(), ApiError> {
    if group.role_of(user_uid) > Some(HIGHEST) {
        return Err(forbidden(
            "a token can't change or remove a `maintainer` or an `owner` of a group",
            "an owner of the group does it on /_groups, confirming who they are",
        ));
    }
    Ok(())
}

/// The group, if its owner's token may change its members. `admin_groups:write`
/// isn't enough: it would open every repo of every group, which an admin's token
/// never reaches by itself.
async fn managed(ctx: &AppContext, principal: &ApiPrincipal, uids: &PathUids) -> Result<Found, ApiError> {
    require_any(principal, Subject::Groups, Subject::AdminGroups, Level::Write)?;
    let found = lookup(ctx, principal, uids).await?;
    if found.owned(principal) {
        Ok(found)
    } else {
        Err(forbidden(
            "changing a group's members takes its `owner` role and `groups:write` over it, for an instance admin too",
            "an owner of the group or an instance admin does it on /_groups, confirming who they are",
        ))
    }
}

/// Sets `user`'s tier to `role` in `found`'s group and answers the group.
async fn set_role(
    ctx: &Arc<AppContext>,
    headers: &HeaderMap,
    principal: &ApiPrincipal,
    found: Found,
    user: &User,
    role: Permission,
    mode: Mode,
) -> Result<Response, ApiError> {
    if role > HIGHEST {
        return Err(forbidden(
            "a token gives no role above `developer` in a group",
            "an owner of the group gives it on /_groups, confirming who they are",
        ));
    }
    within_reach(&found.group, &user.uid)?;
    let mut group = found.group.clone();
    match mode {
        Mode::Apply => {
            domain::set_member(ctx, &mut group, &user.username, permission_name(role), Locale::DEFAULT)
                .await
                .map_err(|e| ApiError::internal(&e))?;
        }
        Mode::DryRun => {
            group.members.insert(user.uid.clone(), role);
        }
    }
    let name = group.name.clone();
    let change = Change {
        group,
        member: Some(&user.uid),
        allowed: Found::owned,
    };
    let response = store_group(ctx, headers, principal, found, change, mode).await?;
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
/// member, legacy grants included (`domain::group::drop_member`),
/// and answers the group. Also reaches a member whose user is gone. Out of the
/// group a user has their default permission on its repos, so one whose
/// default is above [`HIGHEST`] stays: their role is what holds them below it.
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
    let default = users::by_uid(&ctx, &user_uid)
        .await?
        .and_then(|user| user.default_permission);
    let (ctx, principal, headers) = (&ctx, &principal, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            unchanged(ctx, headers, principal, &found, &if_match).await?;
            within_reach(&found.group, &user_uid)?;
            if default > Some(HIGHEST) {
                return Err(forbidden(
                    "without this role the user would have more access to the group's repos, not less",
                    "an owner of the group removes them on /_groups, confirming who they are",
                ));
            }
            let mut group = found.group.clone();
            domain::drop_member(&mut group, &user_uid);
            let name = group.name.clone();
            let change = Change {
                group,
                member: Some(&user_uid),
                allowed: Found::owned,
            };
            let response = store_group(ctx, headers, principal, found, change, mode).await?;
            if mode == Mode::Apply {
                audit::record_account(ctx, principal, "group.remove_member", &name, Some(user_uid.to_string())).await;
            }
            Ok(response)
        })
        .await;
    Ok(response)
}
