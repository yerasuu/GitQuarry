//! What an edit or a renewal doesn't give back to the token of somebody who
//! isn't an instance admin, nor a new one gets. Nothing here runs on demotion, which
//! revokes the ones that reach the whole instance ([`super::revoke_administering`]):
//! any other stays as it is stored until somebody writes it.

use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::{ApiGrant, PersonalAccessToken};
use crate::auth::token_permissions::{CreateIn, Level, Subject};
use crate::storage::uid::Uid;
use anyhow::Result;

/// Past the cache, which may still have an admin who has just been demoted.
pub(super) async fn is_admin(ctx: &AppContext, owner: &Uid) -> Result<bool> {
    let owner = access::resolve_user_uid(ctx.latest_backend().as_ref(), &ctx.cipher, owner).await?;
    Ok(owner.is_some_and(|owner| owner.is_admin))
}

/// Whether it makes repos in any namespace once its owner is an instance admin.
pub(super) fn creates_anywhere(token: &PersonalAccessToken) -> bool {
    let grant = token.api.as_ref().map(ApiGrant::translated);
    grant.is_some_and(|grant| grant.create_in == Some(CreateIn::Instance))
}

/// Whether `token` has [`CreateIn::Instance`] as `repo:admin` gives it to anybody:
/// `settings:write` tells that name from a token somebody asked `instance` for.
fn by_repo_admin(token: &PersonalAccessToken) -> bool {
    let grant = token.api.as_ref().map(ApiGrant::translated);
    grant.is_some_and(|grant| grant.permissions.get(&Subject::Settings) >= Some(&Level::Write))
}

/// Whether `token` has to go when its owner stops being an instance admin or, with
/// `promoting`, before they become one. Those `repo:admin` lets create
/// anywhere are left alone then: releases up to 0.8.0 gave that to everybody's, so
/// it doesn't say that the owner was an admin before.
pub(super) fn reaches_instance(token: &PersonalAccessToken, promoting: bool) -> bool {
    token.api.as_ref().is_some_and(ApiGrant::administers_instance)
        || creates_anywhere(token) && !(promoting && by_repo_admin(token))
}

/// Takes [`CreateIn::Instance`] and `repo:create` off `after`, for an owner who
/// isn't an instance admin, where `repo:admin` put them there: it says both for
/// anybody, so refusing those tokens would stop every one of them from being
/// renewed, and neither does anything for such an owner. One that somebody asked
/// `instance` for is left to be refused. Whether it took them.
pub(super) fn drop_inert_creation(before: &PersonalAccessToken, after: &mut PersonalAccessToken) -> bool {
    if !(by_repo_admin(before) || by_repo_admin(after)) || !creates_anywhere(after) {
        return false;
    }
    let Some(api) = after.api.as_mut() else {
        return false;
    };
    let mut grant = api.translated().into_owned();
    grant.create_in = None;
    grant.permissions.remove(&Subject::RepoCreate);
    grant.adds_created &= grant.permissions.contains_key(&Subject::Fork);
    *api = grant;
    true
}
