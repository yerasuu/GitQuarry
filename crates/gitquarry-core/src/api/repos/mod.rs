//! `/_api/v1/repos…` (kb #415, decisions #140 and #426): list, view,
//! create, fork and the general settings of a repo, for an agent or the `gq`
//! CLI. A repo is addressed by its `uid` (`/repos/{uid}`), which a rename
//! or move never changes; `GET /repos?full_name=` finds the uid of a name.
//!
//! A token only ever reaches the repos it names, so the list pages through
//! those and never through the whole instance. A repo a create or fork
//! makes is not added to the token, but recorded as the token's own, which
//! the token may then add to its scope itself (`api::tokens`).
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
use crate::git::lfs;
use crate::storage::entities::{RepoConfig, Visibility};
use crate::storage::remote::Remote;
use crate::storage::uid::Uid;
use crate::validate;
use axum::extract::rejection::PathRejection;
use axum::extract::{FromRequestParts, Path, RawPathParams};
use axum::http::request::Parts;
use axum::http::uri::Authority;
use axum::http::{HeaderMap, header};
use gitquarry_wire::time::format_unix_secs;
use serde::Serialize;
use std::convert::Infallible;

/// A repo's own fields, after the [`Resource`] envelope.
#[derive(Debug, Serialize)]
struct RepoBody {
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
/// moves on every write of the repo's config, pushes included.
fn repo_resource(
    ctx: &AppContext,
    headers: &HeaderMap,
    uid: Option<&Uid>,
    full_name: &str,
    config: &RepoConfig,
    default_branch: Option<String>,
    permission: Option<Permission>,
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
    Resource::new(headers, id, stamps, permission, body)
}

/// The repo's path under [`super::PREFIX`].
fn path(uid: &Uid) -> String {
    format!("/repos/{uid}")
}

fn urls(ctx: &AppContext, headers: &HeaderMap, full_name: &str) -> Urls {
    let web = lfs::base_url(headers).map(|base| format!("{base}/{full_name}"));
    let clone_ssh = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.parse::<Authority>().ok())
        .map(|authority| {
            let port = ctx.ssh_bind.rsplit_once(':').map_or(ctx.ssh_bind.as_str(), |(_, p)| p);
            format!("ssh://{}:{port}/{full_name}", authority.host())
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
    config: RepoConfig,
    config_etag: Option<String>,
}

/// A repo named by `namespace/name` in the request path, validated and
/// resolved, for the endpoints still addressed by name until they move to
/// [`RepoUid`] (kb #426). A repo that doesn't exist or is soft-deleted is
/// `not_found`, the same answer [`ApiPrincipal::require`] gives one the
/// token can't read, so the caller must still check the token against it.
pub(in crate::api) async fn target(
    ctx: &AppContext,
    path: Result<Path<String>, PathRejection>,
) -> Result<Target, ApiError> {
    let Path(raw) = path.map_err(|_| ApiError::new(ErrorCode::InvalidParameter, "the repo path is not valid"))?;
    let full_name = validate::sanitize_path(&raw).map_err(|e| {
        ApiError::new(ErrorCode::InvalidParameter, e.to_string()).with_hint("name the repo as `namespace/name`")
    })?;
    let resolved = ctx
        .resolve_repo(&full_name)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(no_such_repo)?;
    let (config, config_etag) = resolved
        .remote
        .get_repo_config()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    if config.deleted_at.is_some() {
        return Err(no_such_repo());
    }
    Ok(Target {
        full_name,
        resolved,
        config,
        config_etag,
    })
}

/// The `{uid}` segment of a repo resource path, `None` when it isn't a uid
/// [`crate::storage::uid::Uid::new`] could have minted. Never a rejection:
/// [`repo`] answers a malformed uid exactly as a missing repo, and only
/// after the token is authenticated, whatever order a handler lists its
/// extractors in.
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
                    .and_then(|(_, raw)| validate::validate_repo_uid(raw).ok().filter(|uid| uid.as_str() == raw))
            });
        Ok(RepoUid(uid))
    }
}

/// The repo `uid` names, if this request may do `op` on it in `area`, with
/// the request's effective permission there. A uid the token doesn't name is
/// refused before anything is read, so the answer can't time whether the
/// repo exists; a malformed, unknown, soft-deleted or unreadable one is the
/// same [`no_such_repo`].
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
    let uid = uid
        .filter(|uid| principal.ceiling(area, uid).is_some())
        .ok_or_else(no_such_repo)?;
    let resolved = ResolvedRepo {
        remote: ctx.remote_for_uid(&uid),
        uid,
    };
    let (config, config_etag) = resolved
        .remote
        .get_repo_config()
        .await
        .map_err(|e| ApiError::internal(&e))?;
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
        config_etag,
    };
    Ok((target, permission))
}

/// The one answer for a repo this request can't see, whatever the reason,
/// so none of them tells a token that a repo it doesn't name exists.
pub(in crate::api) fn no_such_repo() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such repo for this token").with_hint(
        "address the repo by its uid, which `GET /_api/v1/repos?full_name=namespace/name` gives; \
         the token must name it, see whoami",
    )
}
