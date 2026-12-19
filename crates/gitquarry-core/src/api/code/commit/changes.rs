//! A commit request's body, checked field by field, and what its changes
//! do to the base commit's tree.

use crate::api::error::{ApiError, ErrorCode};
use crate::api::limits::{MAX_COMMIT_CHANGES, MAX_COMMIT_FILE_BYTES};
use crate::api::write::parse;
use crate::git::tree_edit::{self, Edit, Entry};
use crate::validate;
use axum::body::Bytes;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::path::Path;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitInput {
    branch: String,
    /// The branch's head the caller read; with `create_branch`, the commit
    /// to branch from.
    base_sha: String,
    message: String,
    #[serde(default)]
    create_branch: bool,
    changes: Vec<ChangeInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeInput {
    path: String,
    op: Kind,
    content: Option<String>,
    content_base64: Option<String>,
    from: Option<String>,
    executable: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Put,
    Delete,
    Move,
}

/// One checked change.
pub(super) struct Change {
    pub(super) kind: Kind,
    pub(super) path: String,
    /// A move's source.
    pub(super) from: Option<String>,
    /// A put's bytes.
    content: Vec<u8>,
    /// The mode to give the file; the one it has when absent, else not
    /// executable.
    executable: Option<bool>,
}

/// A checked commit request.
pub(super) struct Request {
    pub(super) branch: String,
    pub(super) base_sha: String,
    pub(super) message: String,
    pub(super) create_branch: bool,
    pub(super) changes: Vec<Change>,
}

impl Request {
    /// Every path the request writes or removes, a move's source included.
    pub(super) fn paths(&self) -> impl Iterator<Item = &str> {
        self.changes
            .iter()
            .flat_map(|change| std::iter::once(change.path.as_str()).chain(change.from.as_deref()))
    }
}

fn invalid(field: &str, e: impl Display) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, format!("`{field}`: {e}"))
}

/// Every `/`-separated proper prefix of `path`: `a` and `a/b` of `a/b/c`.
fn parents(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(at, _)| &path[..at])
}

/// The request in `body`, every field checked on its own and the changes
/// against each other: a path appears in one change only, and never under
/// another change's path, so the order they apply in can't matter.
///
/// # Errors
///
/// `invalid_parameter` for a field that is missing or invalid,
/// `request_too_large` past [`MAX_COMMIT_CHANGES`] or
/// [`MAX_COMMIT_FILE_BYTES`].
pub(super) fn parse_request(body: &Bytes) -> Result<Request, ApiError> {
    let input: CommitInput = parse(body)?;
    validate::validate_branch_name(&input.branch).map_err(|e| invalid("branch", e))?;
    validate::validate_sha(&input.base_sha).map_err(|e| invalid("base_sha", e))?;
    if input.message.trim().is_empty() {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            "`message` must not be empty",
        ));
    }
    validate::validate_text_body(&input.message).map_err(|e| invalid("message", e))?;
    if input.changes.is_empty() {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            "`changes` must hold at least one change",
        ));
    }
    if input.changes.len() > MAX_COMMIT_CHANGES {
        return Err(ApiError::new(
            ErrorCode::RequestTooLarge,
            format!("a commit takes at most {MAX_COMMIT_CHANGES} changes"),
        )
        .with_hint("split the changes over several commits"));
    }
    let changes = input
        .changes
        .into_iter()
        .enumerate()
        .map(|(index, change)| checked(index, change))
        .collect::<Result<Vec<_>, _>>()?;
    let request = Request {
        branch: input.branch,
        base_sha: input.base_sha.to_ascii_lowercase(),
        message: input.message,
        create_branch: input.create_branch,
        changes,
    };
    let mut seen = HashSet::new();
    for path in request.paths() {
        if !seen.insert(path) {
            return Err(ApiError::new(
                ErrorCode::InvalidParameter,
                format!("`{path}` is in more than one change"),
            ));
        }
    }
    for path in request.paths() {
        if let Some(parent) = parents(path).find(|parent| seen.contains(parent)) {
            return Err(ApiError::new(
                ErrorCode::InvalidParameter,
                format!("`{path}` is under `{parent}`, which another change touches"),
            ));
        }
    }
    Ok(request)
}

fn checked(index: usize, input: ChangeInput) -> Result<Change, ApiError> {
    let field = |name: &str| format!("changes[{index}].{name}");
    let refuse = |message: &str| {
        Err(ApiError::new(
            ErrorCode::InvalidParameter,
            format!("`changes[{index}]`: {message}"),
        ))
    };
    validate::validate_write_path(&input.path).map_err(|e| invalid(&field("path"), e))?;
    let has_content = input.content.is_some() || input.content_base64.is_some();
    let content = match input.op {
        Kind::Put => {
            if input.from.is_some() {
                return refuse("`from` is only for a move");
            }
            let content = match (input.content, input.content_base64) {
                (Some(text), None) => text.into_bytes(),
                (None, Some(encoded)) => STANDARD
                    .decode(encoded)
                    .map_err(|e| invalid(&field("content_base64"), e))?,
                _ => return refuse("a put takes exactly one of `content` and `content_base64`"),
            };
            if content.len() > MAX_COMMIT_FILE_BYTES {
                return Err(ApiError::new(
                    ErrorCode::RequestTooLarge,
                    format!(
                        "`{}` is over the {MAX_COMMIT_FILE_BYTES} bytes one file may hold",
                        input.path
                    ),
                )
                .with_hint("push a file this large with git instead"));
            }
            content
        }
        Kind::Delete => {
            if has_content || input.from.is_some() || input.executable.is_some() {
                return refuse("a delete takes only `path`");
            }
            Vec::new()
        }
        Kind::Move => {
            if has_content {
                return refuse("a move takes no content");
            }
            let Some(from) = input.from.as_deref() else {
                return refuse("a move needs `from`");
            };
            validate::validate_write_path(from).map_err(|e| invalid(&field("from"), e))?;
            Vec::new()
        }
    };
    Ok(Change {
        kind: input.op,
        path: input.path,
        from: input.from,
        content,
        executable: input.executable,
    })
}

fn mode(executable: Option<bool>, current: Option<&Entry>) -> &'static str {
    let executable = executable.unwrap_or_else(|| current.is_some_and(|entry| entry.mode == "100755"));
    if executable { "100755" } else { "100644" }
}

/// The edits `changes` make to the tree of `base`, checked against what is
/// there, with each put's content written as a blob. A put writes a
/// regular file, over a file or symlink or where there is nothing; a
/// delete removes a file or symlink; a move takes a regular file to a path
/// where there is nothing. None goes through a directory, a file standing
/// where a directory has to be, or a submodule.
///
/// # Errors
///
/// `invalid_parameter` for a change the tree refuses, `internal` when git
/// fails.
pub(super) async fn plan(git_dir: &Path, base: &str, changes: &[Change]) -> Result<Vec<Edit>, ApiError> {
    let mut query: Vec<&str> = changes
        .iter()
        .flat_map(|change| std::iter::once(change.path.as_str()).chain(change.from.as_deref()))
        .flat_map(|path| parents(path).chain(std::iter::once(path)))
        .collect();
    query.sort_unstable();
    query.dedup();
    let tree = tree_edit::entries(git_dir, base, &query)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let mut edits = Vec::with_capacity(changes.len() + 1);
    for change in changes {
        let path = change.path.as_str();
        let current = tree.get(path);
        match change.kind {
            Kind::Put => {
                writable(&tree, path)?;
                if current.is_some_and(|entry| entry.is_tree() || entry.mode == "160000") {
                    return Err(refused(path, "is a directory or a submodule"));
                }
                let sha = tree_edit::write_blob(git_dir, &change.content)
                    .await
                    .map_err(|e| ApiError::internal(&e))?;
                edits.push(Edit::Put {
                    path: change.path.clone(),
                    mode: mode(change.executable, current),
                    sha,
                });
            }
            Kind::Delete => match current {
                Some(entry) if entry.is_file() || entry.mode == "120000" => edits.push(Edit::Remove {
                    path: change.path.clone(),
                }),
                Some(_) => {
                    return Err(refused(
                        path,
                        "is a directory or a submodule; delete its files one by one",
                    ));
                }
                None => return Err(refused(path, "does not exist at `base_sha`")),
            },
            Kind::Move => {
                let from = change.from.as_deref().unwrap_or_default();
                let source = match tree.get(from) {
                    Some(entry) if entry.is_file() => entry,
                    Some(_) => return Err(refused(from, "is not a regular file; only a file moves")),
                    None => return Err(refused(from, "does not exist at `base_sha`")),
                };
                writable(&tree, path)?;
                if current.is_some() {
                    return Err(refused(path, "already exists; delete it in another change first"));
                }
                edits.push(Edit::Remove { path: from.to_string() });
                edits.push(Edit::Put {
                    path: change.path.clone(),
                    mode: mode(change.executable, Some(source)),
                    sha: source.sha.clone(),
                });
            }
        }
    }
    Ok(edits)
}

/// Passes when every directory on the way to `path` is one, or isn't there.
fn writable(tree: &HashMap<String, Entry>, path: &str) -> Result<(), ApiError> {
    match parents(path).find(|parent| tree.get(*parent).is_some_and(|entry| !entry.is_tree())) {
        Some(parent) => Err(refused(parent, &format!("is a file, so `{path}` can't be under it"))),
        None => Ok(()),
    }
}

fn refused(path: &str, why: &str) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, format!("`{path}` {why}"))
        .with_hint("read the tree at `base_sha` with `GET /_api/v1/repos/{uid}/tree`")
}
