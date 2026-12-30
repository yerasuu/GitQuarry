//! `/_api/v1/tokens/self/…`: what a token may change about itself (kb #420).
//!
//! A repo a create or fork makes is not added to the token that made it
//! (`api::repos`), but recorded as that token's own; `add_repos` is how the
//! token then names it. Nothing here reaches a repo the token did not make:
//! an existing repo still takes its owner, in the web UI, to grant it.

use super::audit;
use super::auth::ApiPrincipal;
use super::error::{ApiError, ErrorCode};
use super::repos::{no_such_repo, parse_uid};
use super::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::auth::access;
use crate::auth::domain::pat::{self, MAX_REPOS_PER_TOKEN, ScopeAddition};
use crate::auth::entities::Permission;
use crate::storage::uid::Uid;
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Bounds the reads one request makes: each repo is checked against its
/// provenance and its owner's permission before anything is written.
pub(super) const MAX_REPOS_PER_REQUEST: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddReposBody {
    /// The uid of each repo, as `POST /_api/v1/repos` answered it.
    repos: Vec<String>,
    /// `owner` when absent. Stored at most at the owner's permission on
    /// each repo when the request runs.
    ceiling: Option<Permission>,
}

#[derive(Serialize)]
struct AddReposAnswer {
    token_uid: Uid,
    repos: Vec<AddedRepo>,
    /// How many repos the token names after the request.
    named: usize,
    max_named: usize,
}

/// `added` is `false` for a repo the token already named, which keeps the
/// ceiling and paths it had. `paths` is `null` when the whole repo is open
/// to the token.
#[derive(Serialize)]
struct AddedRepo {
    repo_uid: Uid,
    repo: String,
    ceiling: Permission,
    added: bool,
    paths: Option<BTreeSet<String>>,
}

pub(in crate::api) fn permission_name(permission: Permission) -> &'static str {
    match permission {
        Permission::Guest => "guest",
        Permission::Reporter => "reporter",
        Permission::Developer => "developer",
        Permission::Maintainer => "maintainer",
        Permission::Owner => "owner",
    }
}

fn invalid(message: impl Into<std::borrow::Cow<'static, str>>) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, message)
}

fn scope_full() -> ApiError {
    ApiError::new(
        ErrorCode::TokenScopeFull,
        format!("a token names at most {MAX_REPOS_PER_TOKEN} repos"),
    )
    .with_hint("use another token for the rest of the repos")
}

fn edit_conflict() -> ApiError {
    ApiError::new(ErrorCode::EditConflict, "the token changed while this request ran")
        .with_hint("retry under a new Idempotency-Key")
}

/// The request's repo uids, without repeats; `None` for one that isn't a
/// uid, which [`plan`] answers as a missing repo.
fn repo_uids(raw: &[String]) -> Result<BTreeSet<Option<Uid>>, ApiError> {
    if raw.is_empty() || raw.len() > MAX_REPOS_PER_REQUEST {
        return Err(invalid(format!("`repos` needs 1 to {MAX_REPOS_PER_REQUEST} repos"))
            .with_hint("split a longer list over several requests"));
    }
    Ok(raw.iter().map(|uid| parse_uid(uid)).collect())
}

/// The current name of the repo `uid`, `not_found` once it is gone or
/// soft-deleted.
async fn live_name(ctx: &AppContext, uid: &Uid) -> Result<String, ApiError> {
    let (config, _etag) = ctx
        .remote_for_uid(uid)
        .find_repo_config()
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(no_such_repo)?;
    if config.deleted_at.is_some() || config.full_name.is_empty() {
        return Err(no_such_repo());
    }
    Ok(config.full_name)
}

/// What adding the repo `repo_uid` would do. Every refusal is the
/// `not_found` the rest of the API gives a repo the token can't read,
/// whether the uid is malformed or the repo missing, deleted, made by
/// someone else or out of the owner's reach, so the endpoint can't be used
/// to learn which repos exist. A repo this token neither names nor made is
/// refused before its config is read.
async fn plan(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    repo_uid: Option<Uid>,
    requested: Permission,
) -> Result<AddedRepo, ApiError> {
    let token = principal.token();
    let repo_uid = repo_uid.ok_or_else(no_such_repo)?;
    if let Some(&ceiling) = token.scopes.get(&repo_uid) {
        let paths = token.api.as_ref().and_then(|grant| grant.paths.get(&repo_uid)).cloned();
        return Ok(AddedRepo {
            repo: live_name(ctx, &repo_uid).await?,
            repo_uid,
            ceiling,
            added: false,
            paths,
        });
    }
    let paths = pat::created_paths(ctx, &token.uid, &repo_uid)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(no_such_repo)?;
    let full_name = live_name(ctx, &repo_uid).await?;
    let owner =
        access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, principal.user(), &full_name)
            .await
            .map_err(|e| ApiError::internal(&e))?
            .filter(|&p| p >= Permission::Reporter)
            .ok_or_else(no_such_repo)?;
    Ok(AddedRepo {
        repo_uid,
        repo: full_name,
        ceiling: requested.min(owner),
        added: true,
        paths: (!paths.is_empty()).then_some(paths),
    })
}

/// `POST /_api/v1/tokens/self/repos`: adds repos this token created or
/// forked, named by their uids, to those it names, each at the requested
/// `ceiling` capped by the owner's permission there. Needs [`ApiPrincipal::adds_created`], an option of a token with
/// `repo:create` or `fork:write`. A repo the token already names is left as it is, so a repeat succeeds and changes
/// nothing. All or nothing: one refused repo refuses the request.
pub(super) async fn add_repos(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    if !principal.adds_created() {
        return Err(ApiError::new(
            ErrorCode::Forbidden,
            "this token may not add the repos it creates to itself",
        )
        .with_hint(
            "that takes `adds_created`, an option of `repo:create` and `fork:write`; or the token's owner grants \
             the repo on /_account/pat",
        ));
    }
    let (ctx, principal) = (&ctx, &principal);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body: AddReposBody = parse(&body)?;
            let requested = body.ceiling.unwrap_or(Permission::Owner);
            if requested < Permission::Reporter {
                return Err(invalid("`ceiling` must be at least `reporter`").with_hint("guest grants nothing"));
            }
            let uids = repo_uids(&body.repos)?;
            let mut repos = Vec::with_capacity(uids.len());
            for uid in uids {
                repos.push(plan(ctx, principal, uid, requested).await?);
            }
            let token = principal.token();
            let ceilings: BTreeMap<Uid, Permission> = repos
                .iter()
                .filter(|r| r.added)
                .map(|r| (r.repo_uid.clone(), r.ceiling))
                .collect();
            let mut named = token.scopes.len() + ceilings.len();
            if !ceilings.is_empty() && named > MAX_REPOS_PER_TOKEN {
                return Err(scope_full());
            }
            if mode == Mode::Apply && !ceilings.is_empty() {
                let added = match pat::add_created_repos(ctx, &token.uid, &ceilings)
                    .await
                    .map_err(|e| ApiError::internal(&e))?
                {
                    ScopeAddition::Added(added) => added,
                    ScopeAddition::NotCreated(_) => return Err(no_such_repo()),
                    ScopeAddition::Full => return Err(scope_full()),
                    ScopeAddition::Gone => {
                        return Err(ApiError::new(ErrorCode::InvalidToken, "the bearer token is not valid"));
                    }
                    ScopeAddition::Conflict => return Err(edit_conflict()),
                };
                // A concurrent request of the same token may have added some
                // of them first; those are reported as already named.
                named = named + added.len() - ceilings.len();
                for repo in repos.iter_mut().filter(|r| r.added) {
                    repo.added = added.contains(&repo.repo_uid);
                    if repo.added {
                        audit::record(
                            ctx,
                            principal,
                            "pat.add_repo",
                            &repo.repo_uid,
                            &repo.repo,
                            Some(format!("token={} ceiling={}", token.uid, permission_name(repo.ceiling))),
                        )
                        .await;
                    }
                }
            }
            let answer = AddReposAnswer {
                token_uid: token.uid.clone(),
                repos,
                named,
                max_named: MAX_REPOS_PER_TOKEN,
            };
            Ok(Json(answer).into_response())
        })
        .await;
    Ok(response)
}
