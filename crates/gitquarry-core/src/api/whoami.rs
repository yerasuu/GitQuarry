use super::auth::{ApiPrincipal, Area};
use super::cursor::{self, Page, PageRequest};
use super::error::ApiError;
use super::token_grant::GrantBody;
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::domain::pat;
use crate::auth::entities::Permission;
use crate::auth::token_permissions::{Level, Subject};
use crate::storage::entities::RepoConfig;
use crate::storage::settings;
use crate::storage::uid::Uid;
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::collections::BTreeSet;
use std::ops::Bound;
use std::sync::Arc;

#[derive(Serialize)]
struct Whoami<'a> {
    user: UserInfo<'a>,
    token: TokenInfo<'a>,
    repos: Page<NamedRepo<'a>>,
}

#[derive(Serialize)]
struct UserInfo<'a> {
    uid: &'a Uid,
    username: &'a str,
    is_admin: bool,
}

#[derive(Serialize)]
struct TokenInfo<'a> {
    uid: &'a Uid,
    label: &'a str,
    created_at: &'a str,
    expires_at: Option<&'a str>,
    last_used_at: Option<&'a str>,
    #[serde(flatten)]
    grant: GrantBody,
    namespaces: Vec<PlaceInfo<'a>>,
}

/// A place whose repos, those to come and those of its subgroups included, the
/// token reaches with `ceiling`. `namespace` is `null` when it gives the token
/// nothing: the group is gone, or the token's owner is no longer a member.
#[derive(Serialize)]
struct PlaceInfo<'a> {
    uid: &'a Uid,
    kind: &'static str,
    namespace: Option<String>,
    ceiling: Permission,
}

/// `repo` and the permissions are `null` while the repo is soft-deleted and
/// once it is gone; the token keeps naming its uid until revoked. `repo` is
/// also `null` when [`may_name`] says no. `ceiling` is the token's per-repo
/// ceiling before its permissions apply; `paths` is `null` when the whole repo is
/// open to the token.
#[derive(Serialize)]
struct NamedRepo<'a> {
    repo_uid: Uid,
    repo: Option<String>,
    ceiling: Permission,
    permission: Option<Permission>,
    tracker_permission: Option<Permission>,
    paths: Option<&'a BTreeSet<String>>,
}

/// Whether the token's owner may learn what the repo of `config` is called: a
/// token can outlive its owner's access, or name a repo they never had access
/// to, and the repo may have been renamed since. An unlisted repo needs a
/// grant too, because its name is the only thing that keeps it from strangers.
///
/// An instance admin's `admin:read` always showed it, up to 0.8.0. None of the
/// permissions it is read as is about repos, so it takes all of them.
async fn may_name(ctx: &AppContext, principal: &ApiPrincipal, config: &RepoConfig) -> anyhow::Result<bool> {
    let administers = [Subject::AdminUsers, Subject::AdminGroups, Subject::AdminTokens]
        .into_iter()
        .all(|subject| principal.may(subject, Level::Read));
    if config.visibility.is_listed() || administers {
        return Ok(true);
    }
    let owner =
        access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, principal.user(), &config.full_name)
            .await?;
    Ok(owner >= Some(Permission::Reporter))
}

/// `GET /_api/v1/whoami`: the token's owner, the token with the places it
/// names, and one page of the repos it names one by one with what it may do on
/// each right now. The token is read past every cache: `gq mcp` approves the
/// answer's `X-GitQuarry-Token-Version` by what it says the token holds, and takes the
/// answer for what the token was at any earlier request, which another instance
/// may have served, and drops what that one answered if it has been given more.
pub(super) async fn handler(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    page: PageRequest,
) -> Result<Response, ApiError> {
    let principal = principal.as_stored_now(&ctx).await?;
    let user = principal.user();
    let token = principal.token();
    // Bound to the token, so one token's cursor never pages another's repos.
    let scope = format!("whoami.scopes:{}", token.uid);
    let after = page.position(&ctx.cipher, &scope)?.map(Uid::from);
    let lower = after.as_ref().map_or(Bound::Unbounded, Bound::Excluded);
    let mut remaining = token.scopes.range((lower, Bound::Unbounded));

    let backend = ctx.backend();
    let mut items = Vec::with_capacity(page.limit().min(token.scopes.len()));
    for (repo_uid, &ceiling) in remaining.by_ref().take(page.limit()) {
        let config = settings::find_repo_config(backend.as_ref(), repo_uid.as_str(), &ctx.cipher)
            .await
            .map_err(|e| ApiError::internal(&e))?
            .filter(|(config, _etag)| config.deleted_at.is_none() && !config.full_name.is_empty())
            .map(|(config, _etag)| config);
        let (repo, permission, tracker_permission) = if let Some(config) = config {
            let permission = principal
                .permission_on(&ctx, Area::Repo, repo_uid, &config.full_name)
                .await
                .map_err(|e| ApiError::internal(&e))?;
            let tracker_permission = principal
                .permission_on(&ctx, Area::Tracker, repo_uid, &config.full_name)
                .await
                .map_err(|e| ApiError::internal(&e))?;
            let named = may_name(&ctx, &principal, &config)
                .await
                .map_err(|e| ApiError::internal(&e))?;
            (named.then_some(config.full_name), permission, tracker_permission)
        } else {
            (None, None, None)
        };
        items.push(NamedRepo {
            repo_uid: repo_uid.clone(),
            repo,
            ceiling,
            permission,
            tracker_permission,
            paths: principal.confined_to(repo_uid),
        });
    }
    let next_cursor = match (remaining.next(), items.last()) {
        (Some(_), Some(last)) => Some(cursor::seal(&ctx.cipher, &scope, last.repo_uid.as_str())?),
        _ => None,
    };

    let mut namespaces = Vec::with_capacity(token.namespaces.len());
    for (uid, &ceiling) in &token.namespaces {
        let namespace = pat::place_name(&ctx, token, uid)
            .await
            .map_err(|e| ApiError::internal(&e))?;
        let kind = if *uid == token.owner_uid { "user" } else { "group" };
        namespaces.push(PlaceInfo {
            uid,
            kind,
            namespace,
            ceiling,
        });
    }

    let body = Whoami {
        user: UserInfo {
            uid: &user.uid,
            username: &user.username,
            is_admin: user.is_admin,
        },
        token: TokenInfo {
            uid: &token.uid,
            label: &token.label,
            created_at: &token.created_at,
            expires_at: token.expires_at.as_deref(),
            last_used_at: token.last_used_at.as_deref(),
            grant: GrantBody::from(token),
            namespaces,
        },
        repos: Page { items, next_cursor },
    };
    Ok(Json(body).into_response())
}
