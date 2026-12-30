//! What an edit or a renewal doesn't give back to the token of somebody who
//! isn't an instance admin. Nothing here runs on demotion, which revokes the ones
//! with permissions over the instance ([`super::revoke_administering`]): any other
//! stays as it is stored until somebody writes it.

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

/// Takes [`CreateIn::Instance`] and `repo:create` off `after`, for an owner who
/// isn't an instance admin, where `repo:admin` put them there: it says both for
/// anybody, so refusing those tokens would stop every one of them from being
/// renewed, and neither does anything for such an owner. `settings:write` tells
/// that name from a token somebody asked `instance` for, which is left to be
/// refused. Whether it took them.
pub(super) fn drop_inert_creation(before: &PersonalAccessToken, after: &mut PersonalAccessToken) -> bool {
    let settings = |grant: &ApiGrant| grant.translated().permissions.get(&Subject::Settings) >= Some(&Level::Write);
    let by_repo_admin = [before, after]
        .iter()
        .any(|token| token.api.as_ref().is_some_and(settings));
    if !by_repo_admin || !creates_anywhere(after) {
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
