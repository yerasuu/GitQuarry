//! `/_api/v1/repos…` and `/_api/v1/forks/…` (kb #415, decision #140): list,
//! view, create, fork and the general settings of a repo, for an agent or
//! the `gq` CLI.
//!
//! A token only ever reaches the repos it names, so the list pages through
//! those and never through the whole instance. A repo a create or fork
//! makes is not added to the token, but recorded as the token's own, which
//! the token may then add to its scope itself (`api::tokens`).
//! Every repo answer has the [`RepoBody`] shape, whichever endpoint gave it.

mod read;
mod write;

pub(super) use read::{list, view};
pub(super) use write::{create, fork, update};

use super::error::{ApiError, ErrorCode};
use crate::app::{AppContext, ResolvedRepo};
use crate::auth::entities::Permission;
use crate::git::lfs;
use crate::storage::entities::{RepoConfig, Visibility};
use crate::storage::remote::Remote;
use crate::storage::uid::Uid;
use crate::validate;
use axum::extract::Path;
use axum::extract::rejection::PathRejection;
use axum::http::uri::Authority;
use axum::http::{HeaderMap, header};
use serde::Serialize;

/// One repo as every endpoint here answers it. `uid` is `null` only in a
/// dry run of a create or fork, before one is minted. `permission` is what
/// this request's token may do on the repo now, `null` when it names none.
#[derive(Debug, Serialize)]
struct RepoBody {
    uid: Option<Uid>,
    full_name: String,
    /// `null` for a repo at the top level, with no namespace segment.
    namespace: Option<String>,
    name: String,
    display_name: Option<String>,
    description: Option<String>,
    visibility: Visibility,
    archived: bool,
    /// RFC 3339, UTC. `null` for a repo that predates these stamps, and
    /// in a dry run of a create or fork. `updated_at` moves on every write
    /// of the repo's config, pushes included.
    created_at: Option<String>,
    updated_at: Option<String>,
    /// `null` until the first push sets it.
    default_branch: Option<String>,
    permission: Option<Permission>,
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

/// What [`RepoBody`] takes beyond the stored config.
struct Facts {
    uid: Option<Uid>,
    default_branch: Option<String>,
    permission: Option<Permission>,
}

impl RepoBody {
    fn new(ctx: &AppContext, headers: &HeaderMap, full_name: &str, config: RepoConfig, facts: Facts) -> Self {
        let (namespace, name) = match full_name.rsplit_once('/') {
            Some((ns, name)) => (Some(ns.to_string()), name.to_string()),
            None => (None, full_name.to_string()),
        };
        RepoBody {
            uid: facts.uid,
            full_name: full_name.to_string(),
            namespace,
            name,
            display_name: config.display_name,
            description: config.description,
            visibility: config.visibility,
            archived: config.archived,
            created_at: config.created_at.map(gitquarry_wire::time::format_unix_secs),
            updated_at: config.updated_at.map(gitquarry_wire::time::format_unix_secs),
            default_branch: facts.default_branch,
            permission: facts.permission,
            urls: urls(ctx, headers, full_name),
        }
    }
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

pub(in crate::api) fn no_such_repo() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such repo for this token")
        .with_hint("name the repo as `namespace/name`; the token must name it, see whoami")
}

/// A repo named in the request path, validated and resolved. A repo that
/// doesn't exist or is soft-deleted is `not_found`, the same answer
/// [`super::auth::ApiPrincipal::require`] gives one the token can't read,
/// so the caller must still check the token against it.
pub(in crate::api) struct Target {
    pub(in crate::api) full_name: String,
    pub(in crate::api) resolved: ResolvedRepo,
    config: RepoConfig,
}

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
    let (config, _) = resolved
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
    })
}
