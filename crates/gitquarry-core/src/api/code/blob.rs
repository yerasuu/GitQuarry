use super::{Params, Read, cut, no_such_path};
use crate::api::auth::ApiPrincipal;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::limits::{MAX_BLOB_BYTES, MAX_BLOB_READ_BYTES};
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

/// How far into a file a NUL byte makes it binary, as git's own
/// `buffer_is_binary` looks.
const BINARY_SNIFF_BYTES: usize = 8000;

#[derive(Debug, Serialize)]
struct BlobBody {
    path: String,
    sha: String,
    mode: String,
    size: u64,
    /// Not UTF-8 text; `content` is then `null`.
    binary: bool,
    /// `content` stops before `end` (or the end of the file) because of
    /// the byte cap; ask again from `end_line + 1`.
    truncated: bool,
    /// Lines in the whole file; `null` when the file is too large to count.
    lines: Option<u64>,
    /// The first and last line `content` holds, 1-based; `null` when it
    /// holds none.
    start_line: Option<u64>,
    end_line: Option<u64>,
    content: Option<String>,
}

/// The lines of `text` from `start` to `end` (1-based, inclusive, `None` for
/// the last), cut at `budget` bytes on a line boundary, or inside the first
/// line when even that one doesn't fit.
struct Slice<'a> {
    content: &'a str,
    first: Option<u64>,
    last: Option<u64>,
    cut: bool,
}

fn slice(text: &str, start: u64, end: Option<u64>, budget: usize) -> Slice<'_> {
    let mut from = None;
    let mut to = 0;
    let mut first = None;
    let mut last = None;
    let mut cut_short = false;
    let mut offset = 0;
    for (number, line) in (1u64..).zip(text.split_inclusive('\n')) {
        let line_start = offset;
        offset += line.len();
        if number < start {
            continue;
        }
        if end.is_some_and(|end| number > end) {
            break;
        }
        let begin = *from.get_or_insert(line_start);
        if offset - begin > budget {
            cut_short = true;
            if first.is_none() {
                let partial = cut(line, budget);
                return Slice {
                    content: partial,
                    first: Some(number),
                    last: Some(number),
                    cut: true,
                };
            }
            break;
        }
        to = offset;
        first.get_or_insert(number);
        last = Some(number);
    }
    Slice {
        content: from.and_then(|from| text.get(from..to)).unwrap_or_default(),
        first,
        last,
        cut: cut_short,
    }
}

/// `GET /_api/v1/code/blob/{namespace/name}?path=[&rev=&start=&end=]`: the
/// text of the file at `path`, or the lines `start` to `end` of it, cut at
/// the byte cap; a binary file answers its facts with no content.
pub(in crate::api) async fn blob(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    rev: RevisionRequest,
    repo: Result<Path<String>, PathRejection>,
    uri: Uri,
) -> Result<Response, ApiError> {
    let params = Params::new(&uri);
    let path = params.path();
    if path.is_empty() {
        return Err(ApiError::new(ErrorCode::InvalidParameter, "`path` is required")
            .with_hint("name the file to read from the repo root, e.g. `src/main.rs`"));
    }
    let start = params.positive("start")?.unwrap_or(1);
    let end = params.positive("end")?;
    if end.is_some_and(|end| end < start) {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            "`end` must not be before `start`",
        ));
    }
    let read = Read::open(&ctx, &principal, repo, path, &rev).await?;
    let entry = browse::entry_at(read.git_dir(), read.sha(), path)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(no_such_path)?;
    if entry.kind != "blob" {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            "`path` names a directory or submodule, not a file",
        )
        .with_hint("list a directory with the tree endpoint"));
    }
    let (bytes, read_cut) = browse::read_blob_capped(read.git_dir(), &entry.sha, MAX_BLOB_READ_BYTES)
        .await
        .map_err(|e| ApiError::internal(&e))?;

    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => Some(text),
        // Invalid UTF-8 is binary, unless it is only the read cutting the
        // last character in two.
        Err(e) => (read_cut && e.error_len().is_none())
            .then(|| bytes.get(..e.valid_up_to()))
            .flatten()
            .and_then(|valid| std::str::from_utf8(valid).ok()),
    }
    .filter(|_| !bytes.iter().take(BINARY_SNIFF_BYTES).any(|&b| b == 0));

    let mut body = BlobBody {
        path: path.to_string(),
        sha: entry.sha,
        mode: entry.mode,
        size: entry.size.unwrap_or(bytes.len() as u64),
        binary: text.is_none(),
        truncated: false,
        lines: None,
        start_line: None,
        end_line: None,
        content: None,
    };
    if let Some(text) = text {
        // A read cut leaves a partial last line, which is not answered.
        let text = if read_cut {
            text.rfind('\n').and_then(|i| text.get(..=i)).unwrap_or_default()
        } else {
            text
        };
        let total = text.split_inclusive('\n').count() as u64;
        if start > total.max(1) && !read_cut {
            return Err(ApiError::new(
                ErrorCode::InvalidParameter,
                format!("`start` is past the end of the file, which has {total} lines"),
            ));
        }
        let budget = ctx.api_limits.content_budget(MAX_BLOB_BYTES);
        let slice = slice(text, start, end, budget);
        let wanted_past_read = read_cut && end.is_none_or(|end| end > slice.last.unwrap_or(0));
        body.truncated = slice.cut || wanted_past_read;
        body.lines = (!read_cut).then_some(total);
        body.start_line = slice.first;
        body.end_line = slice.last;
        body.content = Some(slice.content.to_string());
    }
    Ok(Json(Pinned {
        revision: &read.revision,
        body,
    })
    .into_response())
}
