//! `/_api/v1/repos/{uid}/{branches,tags}` (kb #1368): making and deleting the
//! branches and tags of a repo without a clone.
//!
//! Both land through [`mirror::receive`], as a git push does, so everything that
//! refuses a push refuses them: protected branches and tags, the default branch,
//! a tag with a release, the owner's quota, a ref that moved meanwhile. What a
//! push starts, they start too.
//!
//! They need `refs:write`, which no older token has, and `Developer` from the
//! token and its owner both. A token confined to paths gets neither: a ref names
//! a whole tree, which no path list can narrow.

use super::audit;
use super::auth::{ApiPrincipal, Area};
use super::error::{ApiError, ErrorCode};
use super::landing;
use super::releases::{capture, segment};
use super::repos::{RepoUid, Target, repo};
use super::resource::{Id, Operation, Resource, Stamps};
use super::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::auth::token_permissions::{Level, Subject};
use crate::events;
use crate::git::{self, browse};
use crate::mirror::{self, Landing, RefUpdate, Repository};
use crate::validate;
use axum::Json;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone, Copy)]
enum Kind {
    Branch,
    Tag,
}

impl Kind {
    fn noun(self) -> &'static str {
        match self {
            Kind::Branch => "branch",
            Kind::Tag => "tag",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Kind::Branch => "refs/heads/",
            Kind::Tag => "refs/tags/",
        }
    }

    /// Before `name` reaches the manifest, git or a file of the mirror.
    fn check(self, name: &str) -> Result<(), ApiError> {
        let checked = match self {
            Kind::Branch => validate::validate_branch_name(name),
            Kind::Tag => validate::validate_tag_name(name),
        };
        checked.map_err(|e| invalid("name", &e))
    }
}

fn invalid(field: &str, e: &anyhow::Error) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, format!("`{field}`: {e}"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    name: String,
    /// A branch, tag or commit; an annotated tag stands for its commit.
    target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteInput {
    /// Deletes the ref only while it is here.
    sha: Option<String>,
}

#[derive(Serialize)]
struct RefBody {
    name: String,
    #[serde(rename = "ref")]
    refname: String,
    /// What the ref holds, or held until it was deleted: a commit, or the tag
    /// object of an annotated tag.
    sha: String,
}

/// The name segment of a ref's path, checked only by [`Kind::check`], once the
/// handler has asked for the repo; `None` when it can't be decoded.
pub(in crate::api) struct RefName(Option<String>);

impl<S: Send + Sync> FromRequestParts<S> for RefName {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let name = match capture(parts, state, "branch").await {
            Some(name) => Some(name),
            None => capture(parts, state, "tag").await,
        };
        Ok(RefName(name))
    }
}

/// One request on a ref of a repo it may act on.
struct Gate {
    ctx: Arc<AppContext>,
    principal: ApiPrincipal,
    target: Target,
    permission: Permission,
    kind: Kind,
}

impl Gate {
    /// Checks the repo, then the permission, then the token's path list, so the
    /// answer never says more than the token may know.
    async fn open(ctx: Arc<AppContext>, principal: ApiPrincipal, uid: RepoUid, kind: Kind) -> Result<Gate, ApiError> {
        if !principal.may(Subject::Refs, Level::Write) {
            // Told only of a repo it reads.
            repo(&ctx, &principal, Area::Contents, uid, Operation::Read).await?;
            return Err(ApiError::new(
                ErrorCode::Forbidden,
                "creating or deleting a branch or a tag needs the `refs:write` permission",
            )
            .with_hint("use a token with `refs:write`; `contents:write` doesn't include it"));
        }
        let (target, permission) = repo(&ctx, &principal, Area::Refs, uid, Operation::Write).await?;
        principal.require_whole_repo(&target.resolved.uid, "a branch or a tag spans")?;
        Ok(Gate {
            ctx,
            principal,
            target,
            permission,
            kind,
        })
    }

    fn missing(&self, name: &str) -> ApiError {
        let noun = self.kind.noun();
        ApiError::new(ErrorCode::NotFound, format!("no {noun} `{name}` in this repo"))
            .with_hint("send a `/` in the name as `%2F`")
    }

    fn stale(&self, name: &str) -> ApiError {
        let noun = self.kind.noun();
        ApiError::new(
            ErrorCode::StaleHead,
            format!("the {noun} `{name}` is not where this request expected it; nothing was written"),
        )
        .with_hint(format!(
            "look at the {noun} again and retry under a new `Idempotency-Key`"
        ))
    }

    /// Lands `update`, or in a dry run only asks whether it would.
    async fn land(
        &self,
        mode: Mode,
        mirror: &crate::app::Mirror,
        name: &str,
        update: RefUpdate,
    ) -> Result<(), ApiError> {
        let (ctx, principal, uid) = (&self.ctx, &self.principal, &self.target.resolved.uid);
        let push = landing::push_target(ctx, principal, uid, Area::Refs, vec![String::new()]);
        let repository = Repository {
            mirror: &mirror.path,
            objects: &mirror.path,
            landing: Landing::Atomic,
        };
        let actor = Some(principal.user().username.as_str());
        let updates = std::slice::from_ref(&update);
        let outcome = match mode {
            Mode::DryRun => mirror::check_push(&push, repository, actor, updates).await,
            Mode::Apply => mirror::receive(&push, repository, uid.as_str(), actor, updates).await,
        };
        outcome
            .map_err(|e| ApiError::internal(&e))?
            .map_err(|refusal| landing::refused(refusal, || self.stale(name)))
    }

    async fn record(&self, action: &str, name: &str, sha: &str) {
        audit::record(
            &self.ctx,
            &self.principal,
            action,
            &self.target.resolved.uid,
            &format!("{}@{name}", self.target.full_name),
            Some(sha.to_string()),
        )
        .await;
    }

    /// Where the ref's history is read. By its full name, which no other ref and
    /// no commit answers to.
    fn path(&self, refname: &str) -> String {
        format!("/repos/{}/commits?rev={}", self.target.resolved.uid, segment(refname))
    }

    fn resource(&self, headers: &HeaderMap, exists: bool, body: RefBody) -> Resource<RefBody> {
        let id = exists.then(|| (Id::Ref(body.name.clone()), self.path(&body.refname)));
        Resource::new(headers, id, Stamps::default(), Some(self.permission), body)
    }

    async fn create(&self, headers: &HeaderMap, mode: Mode, input: CreateInput) -> Result<Response, ApiError> {
        let CreateInput { name, target } = input;
        self.kind.check(&name)?;
        validate::validate_rev(&target).map_err(|e| invalid("target", &e))?;
        self.target.require_unarchived()?;
        let internal = |e: anyhow::Error| ApiError::internal(&e);
        let latest = landing::latest(&self.ctx, &self.target.resolved.uid);
        let mirror = self.ctx.open_mirror(&latest).await.map_err(internal)?;
        let (manifest, _) = latest.remote.get_manifest().await.map_err(internal)?;
        let refname = format!("{}{name}", self.kind.prefix());
        let noun = self.kind.noun();
        if manifest.refs.contains_key(&refname) {
            return Err(ApiError::new(
                ErrorCode::AlreadyExists,
                format!("{noun} `{name}` already exists"),
            ));
        }
        if let Some(other) = mirror::nested_ref(&manifest.refs, &refname) {
            return Err(ApiError::new(
                ErrorCode::InvalidParameter,
                format!("`name`: `{refname}` and `{other}` can't both exist, one is inside the name of the other"),
            ));
        }
        let sha = commit_at(&mirror.path, &target).await?;
        let update = RefUpdate {
            refname: refname.clone(),
            old: "0".repeat(sha.len()),
            new: sha.clone(),
        };
        self.land(mode, &mirror, &name, update).await?;
        let body = RefBody { name, refname, sha };
        if mode == Mode::DryRun {
            return Ok(Json(self.resource(headers, false, body)).into_response());
        }
        let moved = events::RefUpdate {
            refname: body.refname.clone(),
            old: None,
            new: Some(body.sha.clone()),
        };
        landing::landed(&self.ctx, &self.principal, &self.target.resolved.uid, &mirror, moved).await;
        self.record(&format!("{noun}.create"), &body.name, &body.sha).await;
        let location = format!("{}{}", super::PREFIX, self.path(&body.refname));
        let answer = self.resource(headers, true, body);
        Ok((StatusCode::CREATED, [(header::LOCATION, location)], Json(answer)).into_response())
    }

    async fn delete(
        &self,
        headers: &HeaderMap,
        mode: Mode,
        RefName(name): RefName,
        input: DeleteInput,
    ) -> Result<Response, ApiError> {
        let name =
            name.ok_or_else(|| ApiError::new(ErrorCode::InvalidParameter, "the name in the path can't be decoded"))?;
        self.kind.check(&name)?;
        if let Some(sha) = &input.sha {
            validate::validate_sha(sha).map_err(|e| invalid("sha", &e))?;
        }
        self.target.require_unarchived()?;
        let internal = |e: anyhow::Error| ApiError::internal(&e);
        let latest = landing::latest(&self.ctx, &self.target.resolved.uid);
        let mirror = self.ctx.open_mirror(&latest).await.map_err(internal)?;
        let (manifest, _) = latest.remote.get_manifest().await.map_err(internal)?;
        let refname = format!("{}{name}", self.kind.prefix());
        let sha = manifest.refs.get(&refname).ok_or_else(|| self.missing(&name))?;
        if input.sha.is_some_and(|expected| !expected.eq_ignore_ascii_case(sha)) {
            return Err(self.stale(&name));
        }
        let update = RefUpdate {
            refname: refname.clone(),
            old: sha.clone(),
            new: "0".repeat(sha.len()),
        };
        self.land(mode, &mirror, &name, update).await?;
        let body = RefBody {
            name,
            refname,
            sha: sha.clone(),
        };
        if mode == Mode::Apply {
            let moved = events::RefUpdate {
                refname: body.refname.clone(),
                old: Some(body.sha.clone()),
                new: None,
            };
            landing::landed(&self.ctx, &self.principal, &self.target.resolved.uid, &mirror, moved).await;
            let action = format!("{}.delete", self.kind.noun());
            self.record(&action, &body.name, &body.sha).await;
        }
        Ok(Json(self.resource(headers, true, body)).into_response())
    }
}

/// The commit `target` stands for in `git_dir`, with its whole history there: a
/// ref on one that lacks a part of it would break every clone.
async fn commit_at(git_dir: &Path, target: &str) -> Result<String, ApiError> {
    let internal = |e: anyhow::Error| ApiError::internal(&e);
    if let Some(sha) = browse::resolve_commit(git_dir, target).await.map_err(internal)?
        && git::objects_complete(git_dir, &sha).await.map_err(internal)?
    {
        return Ok(sha);
    }
    Err(ApiError::new(
        ErrorCode::NotFound,
        format!("`target`: `{target}` is no commit of this repo"),
    )
    .with_hint("pass a branch, tag or commit sha the repo has"))
}

async fn run_create(
    ctx: Arc<AppContext>,
    principal: ApiPrincipal,
    uid: RepoUid,
    headers: HeaderMap,
    write: WriteRequest,
    kind: Kind,
) -> Result<Response, ApiError> {
    let gate = Gate::open(ctx, principal, uid, kind).await?;
    let shutdown = gate.ctx.shutdown.clone();
    // To its end even if the client leaves: cut after the ref has landed, it
    // would skip the audit entry and the push event.
    shutdown
        .run_to_end(async move {
            let (gate, headers) = (&gate, &headers);
            write
                .run(&gate.ctx, &gate.principal, |mode, body| async move {
                    gate.create(headers, mode, parse(&body)?).await
                })
                .await
        })
        .await
        .map_err(|e| ApiError::internal(&e))
}

async fn run_delete(
    ctx: Arc<AppContext>,
    principal: ApiPrincipal,
    uid: RepoUid,
    name: RefName,
    headers: HeaderMap,
    write: WriteRequest,
    kind: Kind,
) -> Result<Response, ApiError> {
    let gate = Gate::open(ctx, principal, uid, kind).await?;
    let shutdown = gate.ctx.shutdown.clone();
    // As in `run_create`.
    shutdown
        .run_to_end(async move {
            let (gate, headers) = (&gate, &headers);
            write
                .run(&gate.ctx, &gate.principal, |mode, body| async move {
                    gate.delete(headers, mode, name, parse(&body)?).await
                })
                .await
        })
        .await
        .map_err(|e| ApiError::internal(&e))
}

/// `POST /_api/v1/repos/{uid}/branches`: a branch at `target`. Answers `201`.
pub(in crate::api) async fn create_branch(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    run_create(ctx, principal, uid, headers, write, Kind::Branch).await
}

/// `POST /_api/v1/repos/{uid}/tags`: a lightweight tag at `target`. Answers `201`.
pub(in crate::api) async fn create_tag(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    run_create(ctx, principal, uid, headers, write, Kind::Tag).await
}

/// `DELETE /_api/v1/repos/{uid}/branches/{branch}`: answers the branch as it was.
pub(in crate::api) async fn delete_branch(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    name: RefName,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    run_delete(ctx, principal, uid, name, headers, write, Kind::Branch).await
}

/// `DELETE /_api/v1/repos/{uid}/tags/{tag}`: answers the tag as it was.
pub(in crate::api) async fn delete_tag(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    name: RefName,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    run_delete(ctx, principal, uid, name, headers, write, Kind::Tag).await
}
