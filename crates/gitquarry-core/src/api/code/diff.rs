use super::{Params, Read, literal_pathspec};
use crate::api::auth::ApiPrincipal;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::limits::{MAX_DIFF_BYTES, MAX_DIFF_FILES};
use crate::api::repos::RepoUid;
use crate::api::revision::{Pinned, RevisionRequest};
use crate::app::AppContext;
use crate::git::browse;
use axum::Json;
use axum::extract::State;
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::path::Path;
use std::sync::Arc;

/// Bytes of `git diff --numstat` read to list the files; far above what
/// [`MAX_DIFF_FILES`] paths take.
const FILE_LIST_SCAN_BYTES: u64 = 4 * 1024 * 1024;

/// What one file entry costs the answer beside its path, for the patch's
/// share of the byte budget.
const FILE_ENTRY_OVERHEAD: usize = 64;

#[derive(Debug, Serialize)]
struct File {
    path: String,
    /// `null` for a binary file.
    additions: Option<u64>,
    deletions: Option<u64>,
    binary: bool,
}

#[derive(Debug, Serialize)]
pub(in crate::api) struct DiffBody {
    /// The commit `base` resolved to; `revision` is the other side.
    base: String,
    path: String,
    files: Vec<File>,
    /// Unified diff of `files`, ending on a whole line.
    patch: String,
    /// `files` or `patch` stops before the end of the diff because of a
    /// cap; a narrower `path` asks for less.
    truncated: bool,
}

/// `GET /_api/v1/repos/{uid}/diff?base=[&rev=&path=]`: what
/// changed from the tree of `base` to the tree of `rev`, as
/// `git diff base rev -- path` shows it, without rename detection.
pub(in crate::api) async fn diff(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    rev: RevisionRequest,
    uid: RepoUid,
    uri: Uri,
) -> Result<Response, ApiError> {
    let params = Params::new(&uri);
    let path = params.path();
    let base = params.rev("base")?.ok_or_else(|| {
        ApiError::new(ErrorCode::InvalidParameter, "`base` is required")
            .with_hint("pass the branch, tag or commit sha to compare `rev` against")
    })?;
    let read = Read::open(&ctx, &principal, uid, path, &rev).await?;
    let base = browse::resolve_commit(read.git_dir(), base)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(|| {
            ApiError::new(ErrorCode::NotFound, "no such revision in this repo for `base`")
                .with_hint("pass a branch, tag or commit sha the repo has")
        })?;

    let body = compare(&ctx, read.git_dir(), base, read.sha(), path).await?;
    Ok(Json(Pinned {
        revision: &read.revision,
        body,
    })
    .into_response())
}

/// What changed under `path` from the tree of `base` to the tree of `head`,
/// two commits in `git_dir`, within the caps of a diff answer. The caller has
/// checked the token against `path`.
///
/// # Errors
///
/// `internal` if git fails.
pub(in crate::api) async fn compare(
    ctx: &AppContext,
    git_dir: &Path,
    base: String,
    head: &str,
    path: &str,
) -> Result<DiffBody, ApiError> {
    let pathspec = literal_pathspec(path);
    let (mut changes, mut truncated) =
        browse::diff_tree_files(git_dir, &base, head, pathspec.as_deref(), FILE_LIST_SCAN_BYTES)
            .await
            .map_err(|e| ApiError::internal(&e))?;
    if changes.len() > MAX_DIFF_FILES {
        changes.truncate(MAX_DIFF_FILES);
        truncated = true;
    }
    let listed: usize = changes.iter().map(|c| c.path.len() + FILE_ENTRY_OVERHEAD).sum();
    let budget = ctx.api_limits.content_budget(MAX_DIFF_BYTES).saturating_sub(listed);
    let (mut patch, patch_cut) = browse::diff_tree_patch(git_dir, &base, head, pathspec.as_deref(), budget as u64)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    if patch_cut {
        patch.truncate(patch.rfind('\n').map_or(0, |i| i + 1));
        truncated = true;
    }

    let files = changes
        .into_iter()
        .map(|c| File {
            binary: c.additions.is_none(),
            path: c.path,
            additions: c.additions,
            deletions: c.deletions,
        })
        .collect();
    Ok(DiffBody {
        base,
        path: path.to_string(),
        files,
        patch,
        truncated,
    })
}
