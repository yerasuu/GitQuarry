//! What an edit or a renewal doesn't give back to the token of somebody who
//! isn't an instance admin, nor a new one gets, and what a change of that role does to
//! those they have ([`take_instance_reach`]): any other stays as it is stored until
//! somebody writes it.

use super::edit::{Edited, EditedBy};
use super::trail::{record_edited, record_revoked};
use super::{delete_confirmed, try_forget_revoked};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::entities::{ApiGrant, PersonalAccessToken};
use crate::auth::token_permissions::{CreateIn, Level, Subject};
use crate::storage::audit::format_unix_secs;
use crate::storage::uid::Uid;
use crate::storage::{Cas, cas_retry_backoff};
use anyhow::{Result, bail};
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use s3db::Entity;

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
/// `promoting`, before they become one. Those `repo:admin` lets create anywhere only
/// lose that then: releases up to 0.8.0 gave it to everybody's, so it doesn't say
/// that the owner was an admin before.
fn reaches_instance(token: &PersonalAccessToken, promoting: bool) -> bool {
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

/// What a change of the instance admin role did to its account's tokens. Whoever
/// asked for the change has to audit it ([`Self::record`]), also when it failed: no
/// retry finds them again.
#[derive(Debug, Default)]
pub struct RoleTokens {
    pub revoked: Vec<PersonalAccessToken>,
    /// Those left without the creation of repos in any namespace, and working.
    pub narrowed: Vec<Edited>,
}

impl RoleTokens {
    pub fn is_empty(&self) -> bool {
        self.revoked.is_empty() && self.narrowed.is_empty()
    }

    /// The `pat.revoke` or `pat.edit` entry of each. As [`record_revoked`], it never
    /// fails what it tells of.
    pub async fn record(&self, ctx: &AppContext, actor: &str, by: EditedBy<'_>) {
        for token in &self.revoked {
            record_revoked(ctx, actor, token, by).await;
        }
        for edited in &self.narrowed {
            record_edited(ctx, actor, edited, by).await;
        }
    }
}

/// Revokes, whole, every token of `owner_uid` with a permission over the instance or
/// that creates repos in any namespace, for when they aren't an instance admin: it
/// would do all it says again the day they were made one. With `promoting`, for when
/// they are about to be, those that `repo:admin` lets create anywhere only stop
/// creating repos. Adds each to `changed` as it goes, also when it fails.
///
/// The archived copies of revoked tokens open nothing, so not purging them now is
/// only logged: the next revocation retries it.
///
/// # Errors
///
/// One of them may still be stored as it was. The rest are changed all the same.
pub(in crate::auth) async fn take_instance_reach(
    ctx: &AppContext,
    owner_uid: &Uid,
    promoting: bool,
    changed: &mut RoleTokens,
) -> Result<()> {
    let tokens = access::read_every_token_of(ctx.latest_backend().as_ref(), &ctx.cipher, owner_uid).await?;
    let mut kept = None;
    let before = changed.revoked.len();
    for token in tokens {
        let uid = token.uid.clone();
        let settled = if reaches_instance(&token, promoting) {
            delete_confirmed(ctx, &token)
                .await
                .map(|()| changed.revoked.push(token))
        } else if creates_anywhere(&token) {
            stop_creating(ctx, &uid)
                .await
                .map(|edited| changed.narrowed.extend(edited))
        } else {
            Ok(())
        };
        if let Err(e) = settled {
            kept = Some(e.context(format!("token {uid}")));
        }
    }
    if changed.revoked.len() > before {
        try_forget_revoked(ctx).await;
    }
    kept.map_or(Ok(()), Err)
}

/// [`drop_inert_creation`] of the stored token, under its etag. `None` if there was
/// nothing to take by then.
///
/// # Errors
///
/// It may still create repos anywhere.
async fn stop_creating(ctx: &AppContext, uid: &Uid) -> Result<Option<Edited>> {
    const MAX_ATTEMPTS: u32 = 5;
    let mut unanswered = None;
    for attempt in 1..=MAX_ATTEMPTS {
        let backend = ctx.latest_backend();
        let (Some(before), etag) = PersonalAccessToken::get(backend.as_ref(), &ctx.cipher, uid.as_str()).await? else {
            return Ok(None);
        };
        let mut after = before.clone();
        if !drop_inert_creation(&before, &mut after) {
            if creates_anywhere(&before) {
                bail!("the token was changed meanwhile and creates repos in any namespace");
            }
            // A write whose answer was lost, which no retry would find to audit.
            return Ok(unanswered.filter(|sent: &Edited| sent.after.api == before.api));
        }
        after.updated_at = Some(format_unix_secs(unix_secs()));
        access::admit_form(ctx.backend().as_ref(), &ctx.cipher, &after).await?;
        let put = after.put(ctx.backend().as_ref(), &ctx.cipher, etag.as_deref()).await;
        let edited = Edited { before, after };
        match put {
            Ok(Cas::Ok) => return Ok(Some(edited)),
            Err(e) if attempt == MAX_ATTEMPTS => return Err(e),
            Err(e) => {
                tracing::warn!(target: "gitquarry_core::pat", token = %uid, error = %without_contents(&e), "a token wasn't narrowed, trying again");
            }
            Ok(Cas::Conflict) => {}
        }
        unanswered = Some(edited);
        cas_retry_backoff(attempt).await;
    }
    bail!("the token kept changing")
}
