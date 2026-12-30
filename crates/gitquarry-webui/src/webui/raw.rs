//! Raw-export views (`/_raw/{kind}/{repo}`): blob bytes, a mailable patch,
//! a raw diff, snapshot archives, the atom feed, and release assets. Split
//! off `repo::handler_repo`'s `?view=...` dispatch onto their own route
//! tree so a raw response can never share a code path with an HTML page —
//! every handler here returns a bare [`Response`], never `AppError`, so
//! there's no `IntoResponse for AppError` to fall back to an HTML error
//! page on a bad ref, a missing blob, or anything else that goes wrong.

use super::compound_path::{Compound, resolve_compound_path};
use super::repo::{Opened, Purpose, moved, open_repo, require_filename, require_sha, require_tag};
use super::{AppError, State_, effective_locale, export};
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::HeaderMap;
use axum::response::Response;
use gitquarry_core::app::{AppContext, Mirror, ResolvedRepo};
use gitquarry_core::{git, validate};
use std::collections::HashMap;

/// What separates the repo from the branch in `/_raw/plain/<repo>/refs/heads/<branch>/<file>`.
const PLAIN_MARKER: &[&str] = &["refs", "heads"];

/// Why a request isn't answered with what it asked for.
enum Refused {
    /// The repo has another name now: the redirect there.
    Moved(Response),
    Error(AppError),
}

impl<E: Into<AppError>> From<E> for Refused {
    fn from(error: E) -> Self {
        Refused::Error(error.into())
    }
}

/// What every route here is asked with. `kind` and `raw_repo` are the segments of the
/// request's own path.
struct Asked<'a> {
    ctx: &'a AppContext,
    headers: &'a HeaderMap,
    kind: &'a str,
    raw_repo: &'a str,
    query: Option<&'a str>,
}

impl Asked<'_> {
    fn moved(&self, full_name: &str, rest: &[&str]) -> Refused {
        Refused::Moved(moved::redirect(
            &format!("/_raw/{}", self.kind),
            full_name,
            rest,
            self.query,
        ))
    }

    /// The same response for a repo that is hidden, or has lost its config, as for one
    /// that doesn't exist.
    async fn visible_repo(
        &self,
        locale: gitquarry_i18n::Locale,
    ) -> Result<(String, Option<String>, ResolvedRepo), Refused> {
        let name = validate::sanitize_path(self.raw_repo).map_err(AppError::bad_request)?;
        match open_repo(self.ctx, self.headers, &name, Purpose::View).await? {
            // `display_name` comes back too rather than being dropped with the rest
            // of the config: the atom feed's own title needs it.
            Opened::Repo(repo) => Ok((name, repo.config.display_name, repo.resolved)),
            Opened::Moved(now) => Err(self.moved(&now, &[])),
            Opened::Hidden => Err(AppError::not_found(anyhow::anyhow!(
                "{}",
                gitquarry_i18n::shared::repo::repo_not_found_in_bucket(locale, &name)
            ))
            .into()),
        }
    }
}

/// Opens the mirror and resolves its default branch — every raw kind that
/// reads from the git tree (as opposed to `release_asset`, which reads S3
/// directly) needs both.
async fn resolve_mirror_and_default_rev(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    name: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(Mirror, String), AppError> {
    let mirror = ctx.open_mirror_read(resolved).await?;
    let Some(head) = git::browse::resolve_head(&mirror.path).await? else {
        return Err(AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::repo_has_no_commits(locale, name)
        )));
    };
    let default_rev = head.strip_prefix("refs/heads/").unwrap_or(&head).to_string();
    Ok((mirror, default_rev))
}

/// What a handler answers with `result`: its response, its refusal as plain
/// text, or the redirect to the repo's new name.
fn answer(result: Result<Response, Refused>) -> Response {
    match result {
        Ok(response) | Err(Refused::Moved(response)) => response,
        Err(Refused::Error(error)) => error.into_plain_response(),
    }
}

pub(crate) async fn handler_raw_plain(
    State(ctx): State_,
    Path(raw_repo): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let locale = effective_locale(&ctx, &headers).await;
    let asked = Asked {
        ctx: &ctx,
        headers: &headers,
        kind: "plain",
        raw_repo: &raw_repo,
        query: query.as_deref(),
    };
    let result: Result<Response, Refused> = async {
        // GitHub-style `.../refs/heads/{branch...}/{path...}` embedded in
        // the wildcard capture, tried first — see `compound_path`'s module
        // doc for why the split can't just assume a fixed segment count.
        match resolve_compound_path(&ctx, &headers, &raw_repo, PLAIN_MARKER).await? {
            Compound::Path(compound) => {
                return Ok(export::plain(&compound.mirror.path, &compound.branch, &compound.path, locale).await?);
            }
            Compound::Moved(now, rest) => return Err(asked.moved(&now, &rest)),
            Compound::No => {}
        }
        let (name, _display_name, resolved) = asked.visible_repo(locale).await?;
        let (mirror, default_rev) = resolve_mirror_and_default_rev(&ctx, &resolved, &name, locale).await?;
        let rev = params.get("ref").map_or(default_rev.as_str(), String::as_str);
        let path = params.get("path").map_or("", String::as_str);
        validate::validate_rev(rev).map_err(AppError::bad_request)?;
        validate::validate_tree_path(path).map_err(AppError::bad_request)?;
        Ok(export::plain(&mirror.path, rev, path, locale).await?)
    }
    .await;
    answer(result)
}

pub(crate) async fn handler_raw_patch(
    State(ctx): State_,
    Path(raw_repo): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let locale = effective_locale(&ctx, &headers).await;
    let asked = Asked {
        ctx: &ctx,
        headers: &headers,
        kind: "patch",
        raw_repo: &raw_repo,
        query: query.as_deref(),
    };
    let result: Result<Response, Refused> = async {
        let (_name, _display_name, resolved) = asked.visible_repo(locale).await?;
        let mirror = ctx.open_mirror_read(&resolved).await?;
        let sha = require_sha(&params, locale)?;
        Ok(export::patch(&mirror.path, sha).await?)
    }
    .await;
    answer(result)
}

pub(crate) async fn handler_raw_rawdiff(
    State(ctx): State_,
    Path(raw_repo): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let locale = effective_locale(&ctx, &headers).await;
    let asked = Asked {
        ctx: &ctx,
        headers: &headers,
        kind: "rawdiff",
        raw_repo: &raw_repo,
        query: query.as_deref(),
    };
    let result: Result<Response, Refused> = async {
        let (_name, _display_name, resolved) = asked.visible_repo(locale).await?;
        let mirror = ctx.open_mirror_read(&resolved).await?;
        let sha = require_sha(&params, locale)?;
        Ok(export::rawdiff(&mirror.path, sha).await?)
    }
    .await;
    answer(result)
}

pub(crate) async fn handler_raw_snapshot(
    State(ctx): State_,
    Path(raw_repo): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let locale = effective_locale(&ctx, &headers).await;
    let asked = Asked {
        ctx: &ctx,
        headers: &headers,
        kind: "snapshot",
        raw_repo: &raw_repo,
        query: query.as_deref(),
    };
    let result: Result<Response, Refused> = async {
        let (name, _display_name, resolved) = asked.visible_repo(locale).await?;
        let (mirror, default_rev) = resolve_mirror_and_default_rev(&ctx, &resolved, &name, locale).await?;
        let rev = params.get("ref").map_or(default_rev.as_str(), String::as_str);
        let fmt = params.get("fmt").map_or("tar.gz", String::as_str);
        validate::validate_rev(rev).map_err(AppError::bad_request)?;
        // Dropped before archiving, not held through it: `git archive` over
        // a large tree can take a while, and every other view of this repo
        // waits on this same per-repo lock — same reasoning as
        // `webui::repo::releases::generate_source_archives`'s doc comment.
        let git_dir = mirror.path.clone();
        drop(mirror);
        Ok(export::snapshot(&git_dir, &name, rev, fmt, locale).await?)
    }
    .await;
    answer(result)
}

pub(crate) async fn handler_raw_atom(
    State(ctx): State_,
    Path(raw_repo): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let locale = effective_locale(&ctx, &headers).await;
    let asked = Asked {
        ctx: &ctx,
        headers: &headers,
        kind: "atom",
        raw_repo: &raw_repo,
        query: query.as_deref(),
    };
    let result: Result<Response, Refused> = async {
        let (name, display_name, resolved) = asked.visible_repo(locale).await?;
        let (mirror, default_rev) = resolve_mirror_and_default_rev(&ctx, &resolved, &name, locale).await?;
        Ok(export::atom(&mirror.path, &name, display_name.as_deref(), &default_rev).await?)
    }
    .await;
    answer(result)
}

pub(crate) async fn handler_raw_release_asset(
    State(ctx): State_,
    Path(raw_repo): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let locale = effective_locale(&ctx, &headers).await;
    let asked = Asked {
        ctx: &ctx,
        headers: &headers,
        kind: "release_asset",
        raw_repo: &raw_repo,
        query: query.as_deref(),
    };
    let result: Result<Response, Refused> = async {
        let (name, _display_name, resolved) = asked.visible_repo(locale).await?;
        let tag = require_tag(&params, locale)?;
        let filename = require_filename(&params, locale)?;
        let with_drafts = super::repo::releases::can_write_releases(&ctx, &headers, &name).await?;
        Ok(export::release_asset(&resolved.remote, tag, filename, with_drafts, locale).await?)
    }
    .await;
    answer(result)
}
