//! `/_api/v1/repos…` (kb #415, decisions #140 and #426): list, view,
//! create, fork and the general settings of a repo, for an agent or the `gq`
//! CLI. A repo is addressed by its `uid` (`/repos/{uid}`), which a rename
//! or move never changes; `GET /repos?full_name=` finds the uid of a name.
//!
//! A token only ever reaches the repos it names, so the list pages through
//! those and never through the whole instance. A repo a create or fork
//! makes is not added to the token, but recorded as the token's own, which
//! the token may then name itself (`api::tokens`).
//! Every repo answer is a [`Resource`] around [`RepoBody`], whichever
//! endpoint gave it.

mod read;
mod write;

pub(super) use read::{list, view};
pub(super) use write::{create, fork, update};

use super::auth::{ApiPrincipal, Area};
use super::error::{ApiError, ErrorCode};
use super::resource::{Id, Operation, Resource, Stamps};
use crate::app::{AppContext, ResolvedRepo};
use crate::auth::entities::Permission;
use crate::auth::token_permissions::{Level, Subject};
use crate::client_url;
use crate::storage::entities::{RepoConfig, Visibility};
use crate::storage::remote::Remote;
use crate::storage::uid::Uid;
use crate::validate;
use axum::extract::{FromRequestParts, RawPathParams};
use axum::http::HeaderMap;
use axum::http::request::Parts;
use gitquarry_wire::time::format_unix_secs;
use serde::Serialize;
use std::convert::Infallible;

/// A repo's own fields, after the [`Resource`] envelope.
#[derive(Debug, Serialize)]
pub(in crate::api) struct RepoBody {
    full_name: String,
    /// `null` for a repo at the top level, with no namespace segment.
    namespace: Option<String>,
    name: String,
    display_name: Option<String>,
    description: Option<String>,
    visibility: Visibility,
    archived: bool,
    /// `null` until the first push sets it.
    default_branch: Option<String>,
    urls: Urls,
}

/// Absolute URLs built from the request's own `Host` (and
/// `X-Forwarded-Proto`), as the web UI shows them; `null` without a `Host`.
#[derive(Debug, Serialize)]
struct Urls {
    web: Option<String>,
    clone_http: Option<String>,
    clone_ssh: Option<String>,
}

/// One repo as every endpoint here answers it. `uid` is `None` only for a
/// dry run of a create or fork. The envelope's stamps are the config's:
/// `null` for a repo that predates them and in a dry run, and `updated_at`
/// moves on every write of the repo's config, pushes included. `can` has `write`
/// only with `contents:write`: `settings:write` alone puts `permission` above what
/// writing the code asks.
fn repo_resource(
    ctx: &AppContext,
    headers: &HeaderMap,
    uid: Option<&Uid>,
    full_name: &str,
    config: &RepoConfig,
    default_branch: Option<String>,
    (principal, permission): (&ApiPrincipal, Option<Permission>),
) -> Resource<RepoBody> {
    let (namespace, name) = match full_name.rsplit_once('/') {
        Some((ns, name)) => (Some(ns.to_string()), name.to_string()),
        None => (None, full_name.to_string()),
    };
    let body = RepoBody {
        full_name: full_name.to_string(),
        namespace,
        name,
        display_name: config.display_name.clone(),
        description: config.description.clone(),
        visibility: config.visibility,
        archived: config.archived,
        default_branch,
        urls: urls(ctx, headers, full_name),
    };
    let id = uid.map(|uid| (Id::Uid(uid.clone()), path(uid)));
    let stamps = Stamps {
        created: config.created_at.map(format_unix_secs),
        updated: config.updated_at.map(format_unix_secs),
    };
    let mut resource = Resource::new(headers, id, stamps, permission, body);
    if !principal.may(Subject::Contents, Level::Write) {
        resource.without_write();
    }
    resource
}

/// The repo's path under [`super::PREFIX`].
fn path(uid: &Uid) -> String {
    format!("/repos/{uid}")
}

fn urls(ctx: &AppContext, headers: &HeaderMap, full_name: &str) -> Urls {
    let web = client_url::base_url(headers).map(|base| format!("{base}/{full_name}"));
    let clone_ssh = client_url::host_name(headers).map(|host| {
        let port = ctx.ssh_bind.rsplit_once(':').map_or(ctx.ssh_bind.as_str(), |(_, p)| p);
        format!("ssh://{host}:{port}/{full_name}")
    });
    Urls {
        clone_http: web.clone(),
        web,
        clone_ssh,
    }
}

/// The branch `Manifest::head` names, without `refs/heads/`.
async fn default_branch(remote: &Remote) -> Result<Option<String>, ApiError> {
    let (manifest, _) = remote.get_manifest().await.map_err(|e| ApiError::internal(&e))?;
    Ok(manifest
        .head
        .and_then(|head| head.strip_prefix("refs/heads/").map(str::to_string)))
}

/// A repo named in the request path, resolved, with its config as read
/// and that read's storage etag, which a write passes back so it lands only
/// on the config it was decided on.
pub(in crate::api) struct Target {
    pub(in crate::api) full_name: String,
    pub(in crate::api) resolved: ResolvedRepo,
    pub(in crate::api) config: RepoConfig,
    config_etag: Option<String>,
}

impl Target {
    pub(in crate::api) fn config(&self) -> &RepoConfig {
        &self.config
    }

    /// Refuses a change to what an archived repo holds. Asked inside
    /// `WriteRequest::run`, so a retry of a write that landed before the repo
    /// was archived still gets its stored answer.
    ///
    /// # Errors
    ///
    /// [`archived`].
    pub(in crate::api) fn require_unarchived(&self) -> Result<(), ApiError> {
        if self.config.archived { Err(archived()) } else { Ok(()) }
    }

    /// The repo as `GET /repos/{uid}` answers it, at `permission`.
    pub(in crate::api) async fn resource(
        &self,
        principal: &ApiPrincipal,
        ctx: &AppContext,
        headers: &HeaderMap,
        permission: Permission,
    ) -> Result<Resource<RepoBody>, ApiError> {
        let branch = default_branch(&self.resolved.remote).await?;
        Ok(repo_resource(
            ctx,
            headers,
            Some(&self.resolved.uid),
            &self.full_name,
            &self.config,
            branch,
            (principal, Some(permission)),
        ))
    }
}

/// The one answer for a write to an archived repo.
pub(in crate::api) fn archived() -> ApiError {
    ApiError::new(ErrorCode::Forbidden, "the repo is archived").with_hint("unarchive it in its settings first")
}

/// The `{uid}` segment of a repo resource path, `None` when it isn't a uid
/// [`crate::storage::uid::Uid::new`] could have minted. Never a rejection:
/// [`repo`] answers a malformed uid exactly as a missing repo, and only
/// after the token is authenticated, whatever order a handler lists its
/// extractors in.
#[derive(Clone)]
pub(in crate::api) struct RepoUid(Option<Uid>);

impl<S: Send + Sync> FromRequestParts<S> for RepoUid {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let uid = RawPathParams::from_request_parts(parts, state)
            .await
            .ok()
            .and_then(|params| {
                params
                    .iter()
                    .find(|(name, _)| *name == "uid")
                    .map(|(_, raw)| RepoUid::parse(raw))
            });
        Ok(uid.unwrap_or(RepoUid(None)))
    }
}

impl RepoUid {
    /// A uid given in a request body rather than the path, held to the same
    /// form, so [`repo`] answers it as it answers a path's.
    pub(in crate::api) fn parse(raw: &str) -> RepoUid {
        RepoUid(parse_uid(raw))
    }
}

/// `raw` if it is a uid exactly as [`Uid::new`] would have written it.
pub(in crate::api) fn parse_uid(raw: &str) -> Option<Uid> {
    validate::validate_repo_uid(raw).ok().filter(|uid| uid.as_str() == raw)
}

/// The repo `uid` names, if this request may do `op` on it in `area`, with
/// the request's effective permission there. A uid the token doesn't name is
/// refused before anything is read or, by a token with places, after the same
/// reads as one of no repo, so the answer can't time whether the repo exists; a
/// malformed, unknown, soft-deleted or unreadable one is the same [`no_such_repo`].
///
/// # Errors
///
/// `not_found` as above, `forbidden` for a readable repo where `op` needs
/// more, `internal` on storage failures.
pub(in crate::api) async fn repo(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    area: Area,
    RepoUid(uid): RepoUid,
    op: Operation,
) -> Result<(Target, Permission), ApiError> {
    let uid = uid.ok_or_else(no_such_repo)?;
    let ceiling = principal.ceiling_on_sent(ctx, area, &uid).await;
    if ceiling.map_err(|e| ApiError::internal(&e))?.is_none() {
        return Err(no_such_repo());
    }
    let resolved = ResolvedRepo {
        remote: ctx.remote_for_uid(&uid),
        uid,
    };
    let (config, config_etag) = resolved
        .remote
        .find_repo_config()
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(no_such_repo)?;
    if config.deleted_at.is_some() || config.full_name.is_empty() {
        return Err(no_such_repo());
    }
    let permission = principal
        .require(ctx, area, &resolved.uid, &config.full_name, op.needs())
        .await?;
    let target = Target {
        full_name: config.full_name.clone(),
        resolved,
        config,
        config_etag: Some(config_etag),
    };
    Ok((target, permission))
}

/// The one answer for a repo this request can't see, whatever the reason,
/// so none of them tells a token that a repo it doesn't name exists.
pub(in crate::api) fn no_such_repo() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such repo for this token").with_hint(
        "address the repo by its uid, which `GET /_api/v1/repos?full_name=namespace/name` gives; \
         the token must name it, or a group or namespace it is in, see whoami",
    )
}
