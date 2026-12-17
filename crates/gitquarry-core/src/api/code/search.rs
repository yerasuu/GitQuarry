use super::{Params, Read, cut, literal_pathspec, next_cursor, offset};
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::PageRequest;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::limits::{MAX_SEARCH_LINE_BYTES, MAX_SEARCH_SCAN_BYTES};
use crate::api::revision::{Pinned, RevisionRequest};
use crate::app::AppContext;
use crate::git::browse;
use crate::validate;
use axum::Json;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::sync::Arc;

#[derive(Debug, Serialize)]
struct Match {
    path: String,
    line: u64,
    /// The matching line, cut at [`MAX_SEARCH_LINE_BYTES`].
    text: String,
}

#[derive(Debug, Serialize)]
struct SearchBody {
    query: String,
    path: String,
    items: Vec<Match>,
    next_cursor: Option<String>,
    /// More lines match than the search scans; those past it are never
    /// listed, on any page. A narrower `path` or query reaches them.
    truncated: bool,
}

/// `GET /_api/v1/code/search/{namespace/name}?q=[&rev=&path=&ignore_case=&cursor=&limit=]`:
/// one page of the lines of text files under `path` that contain `q` as a
/// fixed string, in path then line order.
pub(in crate::api) async fn search(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    rev: RevisionRequest,
    page: PageRequest,
    repo: Result<Path<String>, PathRejection>,
    uri: Uri,
) -> Result<Response, ApiError> {
    let params = Params::new(&uri);
    let path = params.path();
    let query = params.get("q").unwrap_or_default();
    validate::validate_query(query).map_err(|e| {
        ApiError::new(ErrorCode::InvalidParameter, format!("`q`: {e}"))
            .with_hint("pass the text to find as `q`; it is matched as a fixed string")
    })?;
    let ignore_case = params.flag("ignore_case")?;
    let read = Read::open(&ctx, &principal, repo, path, &rev).await?;
    read.require_scope(&ctx, path).await?;

    let scope = read.cursor_scope(&principal, "search", &format!("{ignore_case}:{query}\0{path}"));
    let start = offset(&ctx, &page, &scope)?;
    let pathspec = literal_pathspec(path);
    let (found, truncated) = browse::grep(
        read.git_dir(),
        read.sha(),
        query,
        ignore_case,
        pathspec.as_deref(),
        MAX_SEARCH_SCAN_BYTES,
    )
    .await
    .map_err(|e| ApiError::internal(&e))?;
    let more = found.len() > start.saturating_add(page.limit());
    let items: Vec<Match> = found
        .into_iter()
        .skip(start)
        .take(page.limit())
        .map(|m| Match {
            text: cut(&m.text, MAX_SEARCH_LINE_BYTES).to_string(),
            path: m.path,
            line: m.line,
        })
        .collect();
    let next_cursor = next_cursor(&ctx, &scope, more, start, items.len())?;
    let body = SearchBody {
        query: query.to_string(),
        path: path.to_string(),
        items,
        next_cursor,
        truncated,
    };
    Ok(Json(Pinned {
        revision: &read.revision,
        body,
    })
    .into_response())
}
