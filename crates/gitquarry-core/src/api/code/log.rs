use super::{Params, Read, literal_pathspec, next_cursor, offset};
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
struct Author {
    name: String,
    email: String,
}

#[derive(Debug, Serialize)]
struct Commit {
    sha: String,
    author: Author,
    /// The author date, RFC 3339 with its own offset.
    date: String,
    subject: String,
}

#[derive(Debug, Serialize)]
struct LogBody {
    path: String,
    /// The commit `since` resolved to; `null` without one.
    since: Option<String>,
    items: Vec<Commit>,
    next_cursor: Option<String>,
}

/// `GET /_api/v1/code/log/{namespace/name}[?rev=&since=&path=&cursor=&limit=]`:
/// one page of the commits reachable from `rev` and not from `since`, that
/// touch `path` when given, newest first as `git log` orders them.
pub(in crate::api) async fn log(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    rev: RevisionRequest,
    page: PageRequest,
    repo: Result<Path<String>, PathRejection>,
    uri: Uri,
) -> Result<Response, ApiError> {
    let params = Params::new(&uri);
    let path = params.path();
    let since = params.rev("since")?;
    let read = Read::open(&ctx, &principal, repo, path, &rev).await?;
    read.require_scope(&ctx, path).await?;
    let since = match since {
        None => None,
        Some(since) => Some(
            browse::resolve_commit(read.git_dir(), since)
                .await
                .map_err(|e| ApiError::internal(&e))?
                .ok_or_else(|| {
                    ApiError::new(ErrorCode::NotFound, "no such revision in this repo for `since`")
                        .with_hint("pass a branch, tag or commit sha the repo has")
                })?,
        ),
    };

    let scope = read.cursor_scope(
        &principal,
        "log",
        &format!("{}:{path}", since.as_deref().unwrap_or_default()),
    );
    let start = offset(&ctx, &page, &scope)?;
    let revs = since
        .as_ref()
        .map_or_else(|| read.sha().to_string(), |since| format!("{since}..{}", read.sha()));
    let pathspec = literal_pathspec(path);
    let mut commits = browse::log_page_timestamped(
        read.git_dir(),
        &revs,
        page.limit().saturating_add(1),
        start,
        pathspec.as_deref(),
    )
    .await
    .map_err(|e| ApiError::internal(&e))?;
    let more = commits.len() > page.limit();
    commits.truncate(page.limit());
    let next_cursor = next_cursor(&ctx, &scope, more, start, commits.len())?;
    let items = commits
        .into_iter()
        .map(|c| Commit {
            sha: c.sha,
            author: Author {
                name: c.author_name,
                email: c.author_email,
            },
            date: c.date,
            subject: c.subject,
        })
        .collect();
    let body = LogBody {
        path: path.to_string(),
        since,
        items,
        next_cursor,
    };
    Ok(Json(Pinned {
        revision: &read.revision,
        body,
    })
    .into_response())
}
