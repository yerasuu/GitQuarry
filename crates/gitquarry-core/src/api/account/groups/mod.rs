//! `/_api/v1/groups…`: the groups the owner sees and runs, with the web
//! UI's rules (`/_groups`, `/_group/<path>`): a member of a group or of one
//! of its ancestors sees it (`groups:read`), an
//! `owner` anywhere in its chain runs it (`groups:write`, `access::owns_group`), and an instance admin sees and runs
//! every group (`admin_groups:*`) but for its members, see [`members`]. A token
//! held to some groups reaches those and the ones inside them. Creating a top-level
//! group and setting a storage quota stay admin-only, as there; a subgroup
//! only extends a path its parent already holds, so whoever runs the parent
//! may create one. No token deletes a group.

mod members;
mod write;

pub(in crate::api) use members::{add_member, remove_member, update_member};
pub(in crate::api) use write::{create_group, delete_group, update_group};

use super::{PathUids, require_any};
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::{self, Page, PageRequest, PartialPage};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::resource::{Id, Resource, Stamps};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::domain::{group as domain, group_lookup};
use crate::auth::entities::{Group, Permission};
use crate::auth::token_permissions::{Level, Subject, Within};
use crate::storage::remote::WriteGuard;
use crate::storage::uid::Uid;
use crate::validate;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use gitquarry_wire::PartialListing;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// A group's own fields, after the [`Resource`] envelope.
#[derive(Serialize)]
pub(in crate::api) struct GroupBody {
    /// The full path, which is also its repo namespace.
    name: String,
    parent_uid: Option<Uid>,
    description: Option<String>,
    storage_quota_bytes: Option<u64>,
    /// The token owner's own tier here: the highest they hold on the group
    /// or any ancestor; `null` for none.
    role: Option<Permission>,
    /// The group's own members, inherited ones left out, by username with
    /// deleted users last.
    members: Vec<Member>,
}

/// `username` is `null` once the user is gone.
#[derive(Serialize)]
struct Member {
    user_uid: Uid,
    username: Option<String>,
    role: Permission,
}

/// Usernames by uid, read once per request however many groups name them.
#[derive(Default)]
struct Names(HashMap<Uid, Option<String>>);

impl Names {
    async fn of(&mut self, ctx: &AppContext, uid: &Uid) -> Result<Option<String>, ApiError> {
        if let Some(name) = self.0.get(uid) {
            return Ok(name.clone());
        }
        let name = super::users::by_uid(ctx, uid).await?.map(|user| user.username);
        self.0.insert(uid.clone(), name.clone());
        Ok(name)
    }
}

fn path(uid: &Uid) -> String {
    format!("/groups/{uid}")
}

/// `group` as answered, `chain` its ancestors and itself. `uid` is `None`
/// only for a dry run of a create.
async fn group_resource(
    ctx: &AppContext,
    headers: &HeaderMap,
    principal: &ApiPrincipal,
    group: &Group,
    chain: &[Group],
    uid: Option<&Uid>,
    names: &mut Names,
) -> Result<Resource<GroupBody>, ApiError> {
    let me = &principal.user().uid;
    let members_by_uid = group.effective_members();
    let mut members = Vec::with_capacity(members_by_uid.len());
    for (user_uid, role) in members_by_uid {
        members.push(Member {
            username: names.of(ctx, &user_uid).await?,
            user_uid,
            role,
        });
    }
    members.sort_by(|a, b| {
        (a.username.is_none(), &a.username, &a.user_uid).cmp(&(b.username.is_none(), &b.username, &b.user_uid))
    });
    let body = GroupBody {
        name: group.name.clone(),
        parent_uid: group.parent.clone(),
        description: group.description.clone(),
        storage_quota_bytes: group.storage_quota_bytes,
        role: chain.iter().filter_map(|g| g.role_of(me)).max(),
        members,
    };
    let id = uid.map(|uid| (Id::Uid(uid.clone()), path(uid)));
    Ok(Resource::new(headers, id, Stamps::default(), None, body))
}

/// A group the request may see, as stored, with its storage etag and its
/// chain (ancestors first, itself last).
struct Found {
    group: Group,
    etag: Option<String>,
    chain: Vec<Group>,
}

impl Found {
    async fn resource(
        &self,
        ctx: &AppContext,
        headers: &HeaderMap,
        principal: &ApiPrincipal,
    ) -> Result<Resource<GroupBody>, ApiError> {
        let mut names = Names::default();
        group_resource(
            ctx,
            headers,
            principal,
            &self.group,
            &self.chain,
            Some(&self.group.uid),
            &mut names,
        )
        .await
    }

    /// Whether the request may run the group: an `owner` in its chain with
    /// `groups:write` over it, or an instance admin with `admin_groups:write`.
    fn manageable(&self, principal: &ApiPrincipal) -> bool {
        principal.may(Subject::AdminGroups, Level::Write) || self.owned(principal)
    }

    /// The half of [`Self::manageable`] that holds without `admin_groups:write`.
    fn owned(&self, principal: &ApiPrincipal) -> bool {
        principal.may_on_group(Level::Write, &self.chain) && access::owns_group(&principal.user().uid, &self.chain)
    }
}

fn no_such_group() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such group for this token")
        .with_hint("`GET /_api/v1/groups` lists the groups this token sees, `?name=` finds one by its path")
}

fn sees(principal: &ApiPrincipal, chain: &[Group]) -> bool {
    sees_all(principal)
        || (principal.may_on_group(Level::Read, chain) && access::is_group_member(&principal.user().uid, chain))
}

fn sees_all(principal: &ApiPrincipal) -> bool {
    principal.may(Subject::AdminGroups, Level::Read)
}

/// The group `name`, if the request may see it. A hidden one takes the reads of a
/// missing one ([`group_lookup`]).
async fn by_name(ctx: &AppContext, principal: &ApiPrincipal, name: &str) -> Result<Option<Found>, ApiError> {
    let is_seen = |chain: &[Group]| chain.last().is_some_and(|group| group.name == name) && sees(principal, chain);
    let chain = group_lookup::chain_at(ctx, name, sees_all(principal), is_seen)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    match chain {
        Some(chain) => found(ctx, chain).await,
        None => Ok(None),
    }
}

/// The last group of `chain` as a [`Found`].
async fn found(ctx: &AppContext, chain: Vec<Group>) -> Result<Option<Found>, ApiError> {
    let Some(group) = chain.last() else {
        return Ok(None);
    };
    // For its etag, by the caches that have just read it.
    let (stored, etag) = access::get_group(ctx.backend().as_ref(), &ctx.cipher, &group.name)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    Ok(stored
        .filter(|stored| stored.uid == group.uid)
        .map(|group| Found { group, etag, chain }))
}

/// The group `uid` names, if the request may see it; a malformed, unknown
/// or unseen one is the one [`no_such_group`], after the same reads but for the first.
async fn by_uid(ctx: &AppContext, principal: &ApiPrincipal, uid: Option<Uid>) -> Result<Found, ApiError> {
    let uid = uid.ok_or_else(no_such_group)?;
    let is_seen = |chain: &[Group]| sees(principal, chain);
    let chain = group_lookup::chain_of(ctx, &uid, sees_all(principal), is_seen)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(no_such_group)?;
    found(ctx, chain).await?.ok_or_else(no_such_group)
}

/// The group the path's `group_uid` names.
async fn lookup(ctx: &AppContext, principal: &ApiPrincipal, uids: &PathUids) -> Result<Found, ApiError> {
    by_uid(ctx, principal, uids.get("group_uid")).await
}

/// Who may make a change to a group.
type Allowed = fn(&Found, &ApiPrincipal) -> bool;

/// A guard that `allowed` still holds of the group `uid`.
fn group_guard(ctx: &Arc<AppContext>, principal: &ApiPrincipal, uid: &Uid, allowed: Allowed) -> WriteGuard {
    let uid = uid.clone();
    principal.account_guard(ctx, move |ctx, principal| {
        let uid = uid.clone();
        async move { Ok(allowed(&by_uid(&ctx, &principal, Some(uid)).await?, &principal)) }
    })
}

fn not_manager() -> ApiError {
    ApiError::new(
        ErrorCode::Forbidden,
        "running this group needs its `owner` role and `groups:write` over it",
    )
    .with_hint("an owner of the group or an instance admin (with `admin_groups:write`) does it")
}

/// `?name=`, checked at the edge; empty is absent.
fn name_filter(query: Option<&str>) -> Result<Option<String>, ApiError> {
    let mut found = None;
    for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        if key == "name" && !value.is_empty() {
            let clean = validate::sanitize_path(&value).map_err(|e| {
                ApiError::new(ErrorCode::InvalidParameter, format!("`name`: {e}"))
                    .with_hint("pass a group path such as `team` or `team/sub`")
            })?;
            found = Some(clean);
        }
    }
    Ok(found)
}

/// The groups the owner belongs to and their subgroups, of those the token has
/// its permission over.
async fn own_groups(ctx: &AppContext, principal: &ApiPrincipal) -> anyhow::Result<Vec<Group>> {
    let mut groups = domain::member_groups(ctx, &principal.user().uid).await?;
    if let Some(Within::Listed(listed)) = principal.groups() {
        let backend = ctx.backend();
        let mut names = HashSet::with_capacity(listed.len());
        for uid in listed {
            let group = access::resolve_group_uid(backend.as_ref(), &ctx.cipher, uid).await?;
            names.extend(group.map(|group| group.name));
        }
        groups.retain(|group| {
            access::ancestor_group_names(&group.name)
                .iter()
                .any(|name| names.contains(name))
        });
    }
    Ok(groups)
}

/// `GET /_api/v1/groups[?name=]`: one page of the groups the request sees,
/// by path: every group for an instance admin with `admin_groups:read`, else the
/// groups the owner belongs to and their subgroups. `?name=` is how a client
/// finds a path's uid: a page holding that group, or none.
pub(in crate::api) async fn list_groups(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    page: PageRequest,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, ApiError> {
    require_any(&principal, Subject::Groups, Subject::AdminGroups, Level::Read)?;
    let mut names = Names::default();
    if let Some(name) = name_filter(uri.query())? {
        let mut items = Vec::with_capacity(1);
        if let Some(found) = by_name(&ctx, &principal, &name).await? {
            items.push(
                group_resource(
                    &ctx,
                    &headers,
                    &principal,
                    &found.group,
                    &found.chain,
                    Some(&found.group.uid),
                    &mut names,
                )
                .await?,
            );
        }
        return Ok(Json(PartialPage {
            page: Page {
                items,
                next_cursor: None,
            },
            unreadable: 0,
        })
        .into_response());
    }
    let groups = if principal.may(Subject::AdminGroups, Level::Read) {
        access::list_all_groups(&ctx.backend(), &ctx.cipher).await
    } else if principal.may(Subject::Groups, Level::Read) {
        let seen = own_groups(&ctx, &principal).await;
        seen.map(|items| PartialListing { items, unreadable: 0 })
    } else {
        Ok(PartialListing {
            items: Vec::new(),
            unreadable: 0,
        })
    };
    let PartialListing {
        items: mut groups,
        unreadable,
    } = groups.map_err(|e| ApiError::internal(&e))?;
    groups.sort_by(|a, b| a.name.cmp(&b.name));
    let scope = format!("groups.list:{}", principal.token().uid);
    let after = page.position(&ctx.cipher, &scope)?;
    let mut remaining = groups
        .iter()
        .filter(|group| after.as_deref().is_none_or(|after| group.name.as_str() > after));
    let mut items = Vec::with_capacity(page.limit().min(groups.len()));
    let mut last = None;
    let backend = ctx.backend();
    for group in remaining.by_ref().take(page.limit()) {
        last = Some(group.name.as_str());
        let chain = access::ancestor_group_chain(backend.as_ref(), &ctx.cipher, &group.name)
            .await
            .map_err(|e| ApiError::internal(&e))?;
        items.push(group_resource(&ctx, &headers, &principal, group, &chain, Some(&group.uid), &mut names).await?);
    }
    let next_cursor = match (remaining.next(), last) {
        (Some(_), Some(last)) => Some(cursor::seal(&ctx.cipher, &scope, last)?),
        _ => None,
    };
    Ok(Json(PartialPage {
        page: Page { items, next_cursor },
        unreadable,
    })
    .into_response())
}

/// `GET /_api/v1/groups/{group_uid}`: the group and its members, with an
/// `ETag`.
pub(in crate::api) async fn view_group(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uids: PathUids,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_any(&principal, Subject::Groups, Subject::AdminGroups, Level::Read)?;
    let found = lookup(&ctx, &principal, &uids).await?;
    found.resource(&ctx, &headers, &principal).await?.tagged(StatusCode::OK)
}
