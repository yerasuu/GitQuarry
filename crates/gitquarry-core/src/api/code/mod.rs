//! `/_api/v1/code/{tree,blob,log,diff,search}/{namespace/name}` (kb #416,
//! decision #142): read a repo without cloning it, for an agent or the `gq`
//! CLI.
//!
//! The operation comes before the repo in the path because a repo name has
//! any number of segments and the file path is a query parameter: neither
//! can then be mistaken for the other, as `/repos/{*repo}` already takes
//! every path below it.
//!
//! Every read needs `repo:read` on the repo, stays inside the token's path
//! list for it ([`ApiPrincipal::require_path`]), answers at one resolved
//! [`Revision`], and is bounded by the caps in [`crate::api::limits`]: what
//! is over a cap comes back cut and flagged `truncated`, or as a page with a
//! `next_cursor`.

mod blob;
mod diff;
mod log;
mod search;
mod tree;

pub(super) use blob::blob;
pub(super) use diff::diff;
pub(super) use log::log;
pub(super) use search::search;
pub(super) use tree::tree;

use super::auth::{ApiPrincipal, Area};
use super::cursor::{self, PageRequest};
use super::error::{ApiError, ErrorCode};
use super::repos::{Target, target};
use super::revision::{Revision, RevisionRequest};
use crate::app::{AppContext, Mirror};
use crate::auth::entities::Permission;
use crate::git::browse;
use crate::validate;
use axum::extract::Path;
use axum::extract::rejection::PathRejection;
use axum::http::Uri;

/// The query string's parameters; a key given twice keeps its last value,
/// as [`RevisionRequest`] reads `rev`.
struct Params(Vec<(String, String)>);

impl Params {
    fn new(uri: &Uri) -> Params {
        Params(
            form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
                .into_owned()
                .collect(),
        )
    }

    /// The value of `key`; absent and empty are the same.
    fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
    }

    /// `?path=`, `""` (the root) when absent. Checked by
    /// [`ApiPrincipal::require_path`], not here.
    fn path(&self) -> &str {
        self.get("path").unwrap_or_default()
    }

    /// A revision other than `rev`, such as a diff's base, checked as
    /// [`RevisionRequest`] checks `rev`.
    fn rev(&self, key: &str) -> Result<Option<&str>, ApiError> {
        let Some(rev) = self.get(key) else {
            return Ok(None);
        };
        validate::validate_rev(rev).map_err(|e| {
            ApiError::new(ErrorCode::InvalidParameter, format!("`{key}`: {e}"))
                .with_hint("pass a branch, tag or commit sha; ranges are not accepted")
        })?;
        Ok(Some(rev))
    }

    /// A whole number of at least 1, or `None` when absent.
    fn positive(&self, key: &str) -> Result<Option<u64>, ApiError> {
        self.get(key)
            .map(|v| {
                v.parse().ok().filter(|n| *n >= 1).ok_or_else(|| {
                    ApiError::new(
                        ErrorCode::InvalidParameter,
                        format!("`{key}` must be a whole number from 1"),
                    )
                })
            })
            .transpose()
    }

    fn flag(&self, key: &str) -> Result<bool, ApiError> {
        match self.get(key) {
            None | Some("false" | "0") => Ok(false),
            Some("true" | "1") => Ok(true),
            Some(_) => Err(ApiError::new(
                ErrorCode::InvalidParameter,
                format!("`{key}` must be `true` or `false`"),
            )),
        }
    }
}

/// A repo the token may read, its mirror open (and locked against a sync
/// for as long as this lives) and `rev` resolved in it.
struct Read {
    target: Target,
    mirror: Mirror,
    revision: Revision,
}

impl Read {
    /// Checks in this order, so the answer never says more than the token
    /// may know: the repo (`not_found` when the token can't read it), the
    /// path (`invalid_parameter`, then `forbidden` outside the token's
    /// paths), then the revision (`not_found`).
    async fn open(
        ctx: &AppContext,
        principal: &ApiPrincipal,
        repo: Result<Path<String>, PathRejection>,
        path: &str,
        rev: &RevisionRequest,
    ) -> Result<Read, ApiError> {
        let target = target(ctx, repo).await?;
        principal
            .require(
                ctx,
                Area::Repo,
                &target.resolved.uid,
                &target.full_name,
                Permission::Reporter,
            )
            .await?;
        principal.require_path(&target.resolved.uid, path)?;
        let mirror = ctx
            .open_mirror_read(&target.resolved)
            .await
            .map_err(|e| ApiError::internal(&e))?;
        let revision = rev.resolve(&mirror.path).await?;
        Ok(Read {
            target,
            mirror,
            revision,
        })
    }

    fn git_dir(&self) -> &std::path::Path {
        &self.mirror.path
    }

    fn sha(&self) -> &str {
        self.revision.sha()
    }

    /// The scope a cursor of this read is sealed under: one listing of one
    /// token, repo and commit, plus whatever else shapes it (`extra`), so a
    /// cursor never resumes another listing. A branch that moved between
    /// pages is another commit, so its cursor stops opening; a client pages
    /// at the `revision` the first page answered.
    fn cursor_scope(&self, principal: &ApiPrincipal, listing: &str, extra: &str) -> String {
        format!(
            "code.{listing}:{}:{}:{}:{extra}",
            principal.token().uid,
            self.target.resolved.uid,
            self.sha()
        )
    }

    /// Refuses an empty `path` on a repo past `[api] path_required_above_mib`,
    /// for the reads that would otherwise walk all of it.
    async fn require_scope(&self, ctx: &AppContext, path: &str) -> Result<(), ApiError> {
        if !path.is_empty() {
            return Ok(());
        }
        let size = browse::object_store_bytes(self.git_dir())
            .await
            .map_err(|e| ApiError::internal(&e))?;
        if size > ctx.api_limits.path_required_above_bytes() {
            return Err(ApiError::new(
                ErrorCode::InvalidParameter,
                "this repo is too large to read without a `path`",
            )
            .with_hint("pass `path` with the directory or file to read, listed by the tree endpoint"));
        }
        Ok(())
    }
}

/// Where a page starts: `0` for the first, else the offset its cursor holds.
fn offset(ctx: &AppContext, page: &PageRequest, scope: &str) -> Result<usize, ApiError> {
    match page.position(&ctx.cipher, scope)? {
        None => Ok(0),
        Some(position) => position.parse().map_err(|_| {
            ApiError::new(ErrorCode::InvalidCursor, "the cursor is not valid for this listing")
                .with_hint("pass back `next_cursor` from the previous page unchanged, or omit `cursor` to start over")
        }),
    }
}

/// The cursor for the page after one that started at `start` and held
/// `taken` items, if `more` are left.
fn next_cursor(
    ctx: &AppContext,
    scope: &str,
    more: bool,
    start: usize,
    taken: usize,
) -> Result<Option<String>, ApiError> {
    more.then(|| cursor::seal(&ctx.cipher, scope, &(start + taken).to_string()))
        .transpose()
}

/// `path` as a pathspec git matches byte for byte, without globs or other
/// magic; `None` for the root, which needs no pathspec.
fn literal_pathspec(path: &str) -> Option<String> {
    (!path.is_empty()).then(|| format!(":(literal){path}"))
}

fn no_such_path() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such path at this revision")
        .with_hint("list the parent directory with the tree endpoint at the same `rev`")
}

/// The longest prefix of `text` of at most `max` bytes that ends on a
/// character boundary.
fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let end = (0..=max).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0);
    text.get(..end).unwrap_or_default()
}
