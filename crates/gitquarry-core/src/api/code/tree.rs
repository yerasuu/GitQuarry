use super::{Params, Read, next_cursor, no_such_path, offset};
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::PageRequest;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::revision::{Pinned, RevisionRequest};
use crate::app::AppContext;
use crate::git::browse;
use axum::Json;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::sync::Arc;

#[derive(Debug, Serialize)]
struct Entry {
    name: String,
    /// From the repo root, ready to pass back as `path`.
    path: String,
    /// `blob`, `tree` or `commit` (a submodule).
    #[serde(rename = "type")]
    kind: String,
    mode: String,
    /// `null` for a tree or a submodule.
    size: Option<u64>,
    sha: String,
}

#[derive(Debug, Serialize)]
struct TreeBody {
    path: String,
    items: Vec<Entry>,
    next_cursor: Option<String>,
}

/// `GET /_api/v1/code/tree/{namespace/name}[?rev=&path=&cursor=&limit=]`:
/// one page of the directory at `path` (the root when absent), in git's
/// order.
pub(in crate::api) async fn tree(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    rev: RevisionRequest,
    page: PageRequest,
    repo: Result<Path<String>, PathRejection>,
    uri: Uri,
) -> Result<Response, ApiError> {
    let params = Params::new(&uri);
    let path = params.path();
    let read = Read::open(&ctx, &principal, repo, path, &rev).await?;
    if !path.is_empty() {
        let entry = browse::entry_at(read.git_dir(), read.sha(), path)
            .await
            .map_err(|e| ApiError::internal(&e))?
            .ok_or_else(no_such_path)?;
        if entry.kind != "tree" {
            return Err(
                ApiError::new(ErrorCode::InvalidParameter, "`path` names a file, not a directory")
                    .with_hint("read a file with the blob endpoint"),
            );
        }
    }

    let scope = read.cursor_scope(&principal, "tree", path);
    let start = offset(&ctx, &page, &scope)?;
    let entries = browse::ls_tree_sized(read.git_dir(), read.sha(), path)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let more = entries.len() > start.saturating_add(page.limit());
    let sep = if path.is_empty() { "" } else { "/" };
    let items: Vec<Entry> = entries
        .into_iter()
        .skip(start)
        .take(page.limit())
        .map(|entry| Entry {
            path: format!("{path}{sep}{}", entry.name),
            name: entry.name,
            kind: entry.kind,
            mode: entry.mode,
            size: entry.size,
            sha: entry.sha,
        })
        .collect();
    let next_cursor = next_cursor(&ctx, &scope, more, start, items.len())?;
    let body = TreeBody {
        path: path.to_string(),
        items,
        next_cursor,
    };
    Ok(Json(Pinned {
        revision: &read.revision,
        body,
    })
    .into_response())
}
