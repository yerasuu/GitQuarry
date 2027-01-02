//! `/_api/v1/repos/{uid}/members…` (kb #1372): who was given access to a repo by
//! itself, as its settings page lists them, changed up to [`HIGHEST`]. Whoever holds
//! a leaked token could otherwise make themselves an owner and stay one once it is
//! revoked, so the tiers above, and whoever has one, are left to that page, which
//! confirms who asks.
//!
//! They need `members:read` or `members:write`, which no older token has, and
//! `Maintainer` from the token and its owner both, as that page does. So nobody
//! changes their own access here: whoever may ask is above [`HIGHEST`]. As on the
//! page, an archived repo's members change too.

use super::{RepoUid, Target, maintained, parse_uid};
use crate::api::account::PathUids;
use crate::api::audit;
use crate::api::auth::{ApiPrincipal, Area};
use crate::api::cursor::{self, Page, PageRequest, PartialPage};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::tokens::permission_name;
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::{AppContext, REQUEST_BACKEND};
use crate::auth::access;
use crate::auth::entities::{Permission, User};
use crate::auth::token_permissions::{Level, Subject};
use crate::domain::repo::store_permission;
use crate::storage::Cas;
use crate::storage::entities::RepoConfig;
use crate::storage::remote::{AccessLost, WriteGuard};
use crate::storage::uid::Uid;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The highest tier a token gives, and the highest of a user it changes.
const HIGHEST: Permission = Permission::Developer;

const ON_THE_WEB: &str = "an owner of the repo does it in its settings on the web, confirming who they are";

#[derive(Serialize)]
struct MemberBody {
    user_uid: Uid,
    username: String,
    role: Permission,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddInput {
    /// The user's uid.
    user: String,
    role: Permission,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleInput {
    role: Permission,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoFields {}

fn forbidden(message: &'static str) -> ApiError {
    ApiError::new(ErrorCode::Forbidden, message).with_hint(ON_THE_WEB)
}

fn no_such_user() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such user")
        .with_hint("`GET /_api/v1/users?username=<name>` finds a user's uid")
}

fn no_such_member() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such member of this repo").with_hint(
        "`GET /_api/v1/repos/{uid}/members` lists them; whoever reaches the repo through its group isn't one",
    )
}

/// Why `user`, as read, can't be given `role` on the repo, or lose what they were
/// given for `None`; `None` if they can.
async fn refusal(
    ctx: &AppContext,
    config: &RepoConfig,
    repo: &Uid,
    user: &User,
    role: Option<Permission>,
) -> anyhow::Result<Option<ApiError>> {
    let backend = ctx.backend();
    let held = access::permission_by_config(
        backend.as_ref(),
        &ctx.cipher,
        user,
        &config.full_name,
        repo,
        Some(config),
    );
    if held.await? > Some(HIGHEST) {
        return Ok(Some(forbidden(
            "a token can't change or remove whoever is a `maintainer` or an `owner` of the repo, by a group or by \
             default included",
        )));
    }
    if role.is_some() {
        return Ok(None);
    }
    // What they were given stands in the way of what a group or their default gives.
    let mut without = user.clone();
    without.repos.remove(repo);
    let left = access::permission_by_config(
        backend.as_ref(),
        &ctx.cipher,
        &without,
        &config.full_name,
        repo,
        Some(config),
    );
    Ok((left.await? > Some(HIGHEST))
        .then(|| forbidden("without this role the user would have more access to the repo, not less")))
}

/// One write on the members of a repo.
struct Change<'a> {
    ctx: &'a Arc<AppContext>,
    principal: &'a ApiPrincipal,
    target: &'a Target,
    mode: Mode,
}

impl Change<'_> {
    /// The account `uid` and its etag as stored now, past every cache.
    async fn user(&self, uid: &Uid) -> Result<Option<(User, Option<String>)>, ApiError> {
        let ctx = self.ctx;
        let read = async {
            let backend = ctx.backend();
            let Some(found) = access::resolve_user_uid(backend.as_ref(), &ctx.cipher, uid).await? else {
                return Ok(None);
            };
            let (user, etag) = access::get_user(backend.as_ref(), &ctx.cipher, &found.username).await?;
            // Not whoever has taken the name since.
            anyhow::Ok(user.filter(|user| user.uid == *uid).map(|user| (user, etag)))
        };
        REQUEST_BACKEND
            .scope(ctx.latest_backend(), read)
            .await
            .map_err(|e| ApiError::internal(&e))
    }

    /// [`Self::user`] if they were given access to the repo.
    async fn member(&self, uid: Option<Uid>) -> Result<(User, Option<String>, Permission), ApiError> {
        let uid = uid.ok_or_else(no_such_member)?;
        let (user, etag) = self.user(&uid).await?.ok_or_else(no_such_member)?;
        let role = user.repos.get(&self.target.resolved.uid).copied();
        Ok((user, etag, role.ok_or_else(no_such_member)?))
    }

    /// That this request still may, and that `user` hasn't come to hold a tier it
    /// can't touch: what a group gives isn't held by their etag.
    fn guard(&self, user: &User, role: Option<Permission>) -> WriteGuard {
        let repo = &self.target.resolved.uid;
        let sender = self
            .principal
            .settings_guard(self.ctx, Area::Members(Level::Write), repo, Permission::Maintainer);
        let asked = Arc::new((Arc::clone(self.ctx), sender, repo.clone(), user.clone()));
        WriteGuard::new(move || {
            let asked = Arc::clone(&asked);
            let latest = asked.0.latest_backend();
            REQUEST_BACKEND.scope(latest, async move {
                let (ctx, sender, repo, user) = asked.as_ref();
                sender.check().await?;
                let config = ctx.remote_for_uid(repo).find_repo_config().await?;
                let (config, _etag) = config.ok_or(AccessLost::Repo)?;
                match refusal(ctx, &config, repo, user, role).await? {
                    None => Ok(()),
                    Some(_) => Err(AccessLost::Permission.into()),
                }
            })
        })
    }

    /// Gives `user` `role`, or takes away what they were given for `None`.
    async fn store(&self, user: User, etag: Option<&str>, role: Option<Permission>) -> Result<(), ApiError> {
        let (ctx, target) = (self.ctx, self.target);
        let repo = &target.resolved.uid;
        if role > Some(HIGHEST) {
            return Err(forbidden("a token gives no role above `developer` on a repo"));
        }
        let refused = REQUEST_BACKEND
            .scope(ctx.latest_backend(), refusal(ctx, &target.config, repo, &user, role))
            .await;
        if let Some(refused) = refused.map_err(|e| ApiError::internal(&e))? {
            return Err(refused);
        }
        if self.mode == Mode::DryRun {
            return Ok(());
        }
        let guard = self.guard(&user, role);
        let detail = format!("{}: {}", user.username, role.map_or("none", permission_name));
        let stored = ctx
            .while_allowed(Some(&guard), store_permission(ctx, repo, user, etag, role))
            .await?;
        if stored.map_err(|e| ApiError::internal(&e))? == Cas::Conflict {
            return Err(
                ApiError::new(ErrorCode::EditConflict, "the user changed while this request ran")
                    .with_hint("list the members again and retry under a new Idempotency-Key"),
            );
        }
        let name = &target.full_name;
        audit::record(ctx, self.principal, "repo.set_perm", repo, name, Some(detail)).await;
        Ok(())
    }

    async fn make(&self, asked: Asked, body: &Bytes) -> Result<Response, ApiError> {
        let (user, etag, role, answered) = match asked {
            Asked::Add => {
                let input: AddInput = parse(body)?;
                let uid = parse_uid(&input.user).ok_or_else(|| {
                    ApiError::new(ErrorCode::InvalidParameter, "`user` must be a user's uid")
                        .with_hint("`GET /_api/v1/users?username=` gives it")
                })?;
                let (user, etag) = self.user(&uid).await?.ok_or_else(no_such_user)?;
                (user, etag, Some(input.role), input.role)
            }
            Asked::Update(uid) => {
                let RoleInput { role } = parse(body)?;
                let (user, etag, _was) = self.member(uid).await?;
                (user, etag, Some(role), role)
            }
            Asked::Remove(uid) => {
                let NoFields {} = parse(body)?;
                let (user, etag, was) = self.member(uid).await?;
                (user, etag, None, was)
            }
        };
        let answer = MemberBody {
            user_uid: user.uid.clone(),
            username: user.username.clone(),
            role: answered,
        };
        self.store(user, etag.as_deref(), role).await?;
        Ok(Json(answer).into_response())
    }
}

/// What a write asks for; a `None` is a malformed uid.
enum Asked {
    Add,
    Update(Option<Uid>),
    Remove(Option<Uid>),
}

async fn open(ctx: &AppContext, principal: &ApiPrincipal, uid: RepoUid, level: Level) -> Result<Target, ApiError> {
    let about = (Area::Members as fn(Level) -> Area, Subject::Members);
    maintained(ctx, principal, uid, about, level, "a repo's members reach").await
}

async fn change(
    ctx: Arc<AppContext>,
    principal: ApiPrincipal,
    uid: RepoUid,
    write: WriteRequest,
    asked: Asked,
) -> Result<Response, ApiError> {
    let target = open(&ctx, &principal, uid, Level::Write).await?;
    let shutdown = ctx.shutdown.clone();
    // To its end even if the client leaves: cut after the write, it would skip
    // the audit entry.
    shutdown
        .run_to_end(async move {
            let (ctx, principal, target) = (&ctx, &principal, &target);
            write
                .run(ctx, principal, |mode, body| async move {
                    let change = Change {
                        ctx,
                        principal,
                        target,
                        mode,
                    };
                    change.make(asked, &body).await
                })
                .await
        })
        .await
        .map_err(|e| ApiError::internal(&e))
}

/// `GET /_api/v1/repos/{uid}/members`: by username. Whoever reaches the repo by its
/// namespace, a group or their default isn't here, as on the settings page.
pub(in crate::api) async fn list(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    page: PageRequest,
) -> Result<Response, ApiError> {
    let target = open(&ctx, &principal, uid, Level::Read).await?;
    let repo = &target.resolved.uid;
    let scope = format!("repos.members:{}:{repo}", principal.token().uid);
    let after = page.position(&ctx.cipher, &scope)?;
    let granted = access::list_repo_permissions(&ctx.backend(), &ctx.cipher, repo)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let mut rest = granted
        .items
        .iter()
        .filter(|(user, _)| after.as_deref().is_none_or(|after| user.username.as_str() > after));
    let items: Vec<MemberBody> = rest
        .by_ref()
        .take(page.limit())
        .map(|(user, role)| MemberBody {
            user_uid: user.uid.clone(),
            username: user.username.clone(),
            role: *role,
        })
        .collect();
    let next_cursor = match (rest.next(), items.last()) {
        (Some(_), Some(last)) => Some(cursor::seal(&ctx.cipher, &scope, &last.username)?),
        _ => None,
    };
    Ok(Json(PartialPage {
        page: Page { items, next_cursor },
        unreadable: granted.unreadable,
    })
    .into_response())
}

/// `POST /_api/v1/repos/{uid}/members` (`{user, role}`): gives a user access, or
/// another role to one who was given it.
pub(in crate::api) async fn add(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    change(ctx, principal, uid, write, Asked::Add).await
}

/// `PATCH /_api/v1/repos/{uid}/members/{user_uid}` (`{role}`).
pub(in crate::api) async fn update(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    uids: PathUids,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    change(ctx, principal, uid, write, Asked::Update(uids.get("user_uid"))).await
}

/// `DELETE /_api/v1/repos/{uid}/members/{user_uid}`: answers the member as they
/// were. They may still reach the repo as anybody does, or by a group.
pub(in crate::api) async fn remove(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    uids: PathUids,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    change(ctx, principal, uid, write, Asked::Remove(uids.get("user_uid"))).await
}
