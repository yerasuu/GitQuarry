//! `/_api/v1/repos/{uid}/merges[/{number}[/<action>]]` (kb #417, kb #426):
//! merge requests for an agent or the `gq` CLI, over the same
//! `domain::merge_request` the web UI's `/_merges/*` forms call, gated by
//! the same `may_manage`/`may_merge` rules.
//!
//! The collection lists (`GET`) and opens (`POST`); one merge request is
//! read (`GET`, with an `ETag`) and edited (`PATCH`, `If-Match`) at its
//! number; its comments and reviews are listed and its diff read below it;
//! comments and reviews are `POST`ed there too; and each status
//! change is a `POST` action of its own (`merge`, `close`, `reopen`, `ready`,
//! `draft`), so each keeps the precondition and `409` code its
//! `StateChange` or merge gate answers with. A merge request has no uid:
//! its envelope's `uid` is its number.
//!
//! Reads need `merge_requests:read`. Opening, commenting and reviewing need
//! `merge_requests:write` on the token and read on the repo for its owner, as the
//! web UI asks a signed-in reader. Editing, closing, reopening and the
//! draft flag of someone else's merge request need `Developer` from the
//! owner and the token both. So does merging any, under `merge:write`
//! ([`Area::Merge`]) rather than `merge_requests:write`. A token confined to paths in
//! the repo gets none of these: a merge request spans the tree.

mod diff;
mod issues;
mod merge;
mod read;
mod thread;
mod write;

pub(super) use diff::diff;
pub(super) use issues::{LinkedMerge, edit_issues, issues, linked};
pub(super) use merge::merge;
pub(super) use read::{list, status, view};
pub(super) use thread::{comments, reviews};
pub(super) use write::{close, comment, create, draft, edit, ready, reopen, review};

use super::auth::{ApiPrincipal, Area};
use super::error::{ApiError, ErrorCode};
use super::repos::{RepoUid, Target, archived, repo};
use super::resource::{Id, Operation, Resource, Stamps};
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::domain::merge_request::{self as mrs, Rejection, RejectionKind, StatusFilter};
use crate::storage::merge_requests::{MergeRequestMeta, MergeStrategy, MrStatus, ReviewVerdict};
use crate::storage::uid::Uid;
use axum::extract::{FromRequestParts, RawPathParams};
use axum::http::HeaderMap;
use axum::http::request::Parts;
use gitquarry_wire::PartialListing;
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Open,
    Closed,
    Merged,
}

impl From<MrStatus> for Status {
    fn from(status: MrStatus) -> Self {
        match status {
            MrStatus::Open => Status::Open,
            MrStatus::Closed => Status::Closed,
            MrStatus::Merged => Status::Merged,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    Commented,
    Approved,
    ChangesRequested,
}

impl From<ReviewVerdict> for Verdict {
    fn from(verdict: ReviewVerdict) -> Self {
        match verdict {
            ReviewVerdict::Commented => Verdict::Commented,
            ReviewVerdict::Approved => Verdict::Approved,
            ReviewVerdict::ChangesRequested => Verdict::ChangesRequested,
        }
    }
}

impl From<Verdict> for ReviewVerdict {
    fn from(verdict: Verdict) -> Self {
        match verdict {
            Verdict::Commented => ReviewVerdict::Commented,
            Verdict::Approved => ReviewVerdict::Approved,
            Verdict::ChangesRequested => ReviewVerdict::ChangesRequested,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Strategy {
    #[default]
    Merge,
    Squash,
    Rebase,
    FastForward,
}

impl From<Strategy> for MergeStrategy {
    fn from(strategy: Strategy) -> Self {
        match strategy {
            Strategy::Merge => MergeStrategy::Merge,
            Strategy::Squash => MergeStrategy::Squash,
            Strategy::Rebase => MergeStrategy::Rebase,
            Strategy::FastForward => MergeStrategy::FastForward,
        }
    }
}

/// One merge request's own fields, after the [`Resource`] envelope, which
/// carries its `created_at` and `updated_at`; `view` adds to them. `number`
/// is `null` only in a dry run of a create.
#[derive(Debug, Serialize)]
pub(in crate::api) struct MrBody {
    number: Option<u64>,
    title: String,
    description: String,
    status: Status,
    draft: bool,
    author: String,
    /// The repo the source branch lives on: this one, or a fork of it.
    source_repo_uid: Uid,
    source_branch: String,
    target_branch: String,
    labels: Vec<String>,
    assignees: Vec<String>,
    requested_reviewers: Vec<String>,
    merged_at: Option<String>,
    merged_by: Option<String>,
    merge_commit_sha: Option<String>,
}

impl From<MergeRequestMeta> for MrBody {
    fn from(mr: MergeRequestMeta) -> Self {
        MrBody {
            number: (mr.number != 0).then_some(mr.number),
            title: mr.title,
            description: mr.description,
            status: mr.status.into(),
            draft: mr.is_draft,
            author: mr.author,
            source_repo_uid: mr.source_repo,
            source_branch: mr.source_branch,
            target_branch: mr.target_branch,
            labels: mr.labels,
            assignees: mr.assignees,
            requested_reviewers: mr.requested_reviewers,
            merged_at: mr.merged_at,
            merged_by: mr.merged_by,
            merge_commit_sha: mr.merge_commit_sha,
        }
    }
}

/// What the request asks of the repo, before any merge request is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    /// Open, comment, review, or manage one's own: the token must allow
    /// writing, its owner only reading.
    Write,
    /// Merge: `merge_requests:write` is not enough, see [`Area::Merge`].
    Merge,
}

/// Refuses a token confined to paths in `uid`, the target or the source
/// fork of a merge request, since its diff and merge span all of both.
async fn require_whole_repo(ctx: &AppContext, principal: &ApiPrincipal, uid: &Uid) -> Result<(), ApiError> {
    principal.require_whole_repo(ctx, uid, "a merge request spans").await
}

/// Whether a request that may read `uid` in some other area may read its
/// merge requests too, as [`Gate::open`] decides it for [`Access::Read`].
///
/// # Errors
///
/// `internal` on storage failures.
pub(super) async fn may_read(ctx: &AppContext, principal: &ApiPrincipal, uid: &Uid) -> Result<bool, ApiError> {
    if !allows(ctx, principal, Area::MergeRequests, uid, Operation::Read.needs()).await? {
        return Ok(false);
    }
    match require_whole_repo(ctx, principal, uid).await {
        Ok(()) => Ok(true),
        Err(e) if e.code() == ErrorCode::Forbidden => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether the token by itself reaches `needed` in `area` on `uid`.
async fn allows(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    area: Area,
    uid: &Uid,
    needed: Permission,
) -> Result<bool, ApiError> {
    let ceiling = principal.ceiling(ctx, area, uid).await;
    Ok(ceiling.map_err(|e| ApiError::internal(&e))? >= Some(needed))
}

/// A repo the request may act on, and the permission it acts with: the
/// lower of the owner's and the token's.
struct Gate {
    target: Target,
    permission: Permission,
}

impl Gate {
    /// Checks the repo, then the token's path list, then `access`, so the
    /// answer never says more than the token may know: `not_found` for a
    /// repo it can't read, `forbidden` for the rest.
    async fn open(
        ctx: &Arc<AppContext>,
        principal: &ApiPrincipal,
        uid: RepoUid,
        access: Access,
    ) -> Result<Gate, ApiError> {
        let (mut target, permission) = repo(ctx, principal, Area::MergeRequests, uid, Operation::Read).await?;
        let uid = &target.resolved.uid;
        require_whole_repo(ctx, principal, uid).await?;
        let (area, message, hint) = match access {
            Access::Read => return Ok(Gate { target, permission }),
            Access::Write => (
                Area::MergeRequests,
                "this needs the `merge_requests:write` permission on this repo",
                "use a token with `merge_requests:write` whose ceiling on the repo is developer or higher",
            ),
            Access::Merge => (
                Area::Merge,
                "merging needs the `merge:write` permission on this repo",
                "`merge_requests:write` does not merge: use a token with `merge:write` whose ceiling on the repo is developer \
                 or higher, or leave the merge to someone who may",
            ),
        };
        if !allows(ctx, principal, area, uid, Permission::Developer).await? {
            return Err(ApiError::new(ErrorCode::Forbidden, message).with_hint(hint));
        }
        target.resolved = principal.guarded(ctx, &target.resolved, area, vec![String::new()]);
        Ok(Gate { target, permission })
    }

    /// Whether the token and its owner may both merge here right now.
    async fn can_merge(&self, ctx: &AppContext, principal: &ApiPrincipal) -> Result<bool, ApiError> {
        let permission = principal
            .permission_on(ctx, Area::Merge, &self.target.resolved.uid, &self.target.full_name)
            .await
            .map_err(|e| ApiError::internal(&e))?;
        Ok(mrs::may_merge(permission))
    }

    /// `mr` in the [`Resource`] envelope, as every endpoint here answers
    /// one merge request.
    fn resource(&self, headers: &HeaderMap, mr: MergeRequestMeta) -> Resource<MrBody> {
        let (id, stamps) = self.identity(&mr);
        Resource::new(headers, id, stamps, Some(self.permission), MrBody::from(mr))
    }

    /// The envelope's id, path and stamps of `mr`: none of the first two for
    /// the preview of a create, which has no number yet.
    fn identity(&self, mr: &MergeRequestMeta) -> (Option<(Id, String)>, Stamps) {
        let id = (mr.number != 0).then(|| {
            let path = format!("/repos/{}/merges/{}", self.target.resolved.uid, mr.number);
            (Id::Number(mr.number), path)
        });
        let stored = |stamp: &str| (!stamp.is_empty()).then(|| stamp.to_string());
        let stamps = Stamps {
            created: stored(&mr.created_at),
            updated: stored(&mr.updated_at),
        };
        (id, stamps)
    }
}

/// `target`'s merge requests in `status` whose title or description holds
/// `query` as a list's `?q=` matches them, or whose number it names (`12`
/// or `#12`), newest first, each as a list answers it. The caller has
/// checked that the token may read the whole repo, path list included.
///
/// # Errors
///
/// `internal` on storage failures.
pub(in crate::api) async fn matching(
    ctx: &AppContext,
    headers: &HeaderMap,
    target: Target,
    permission: Permission,
    status: StatusFilter,
    query: &str,
) -> Result<PartialListing<Resource<MrBody>>, ApiError> {
    let number = query.strip_prefix('#').unwrap_or(query).parse::<u64>().ok();
    let mrs = mrs::search(ctx, &target.resolved, status, None)
        .await
        .map_err(|e| domain_error(&e))?;
    let gate = Gate { target, permission };
    Ok(PartialListing {
        items: mrs
            .items
            .into_iter()
            .filter(|mr| Some(mr.number) == number || mrs::matches_query(mr, query))
            .map(|mr| gate.resource(headers, mr))
            .collect(),
        unreadable: mrs.unreadable,
    })
}

/// The `{number}` segment of a merge request path, `None` unless it is a
/// whole number from 1 written as `u64` displays it. Never a rejection:
/// [`Self::get`] answers a malformed number exactly as a missing merge
/// request, and only once the handler has checked the repo and the token.
pub(in crate::api) struct MrNumber(Option<u64>);

impl MrNumber {
    fn get(self) -> Result<u64, ApiError> {
        self.0.ok_or_else(no_such_mr)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for MrNumber {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let number = RawPathParams::from_request_parts(parts, state)
            .await
            .ok()
            .and_then(|params| {
                params
                    .iter()
                    .find(|(name, _)| *name == "number")
                    .and_then(|(_, raw)| raw.parse::<u64>().ok().filter(|n| *n >= 1 && n.to_string() == raw))
            });
        Ok(MrNumber(number))
    }
}

/// The one answer for a merge request number that names none, malformed
/// or missing alike.
fn no_such_mr() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such merge request in this repo")
        .with_hint("list the repo's merge requests with `GET /_api/v1/repos/{uid}/merges`")
}

fn invalid(field: &str, e: &anyhow::Error) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, format!("`{field}`: {e}"))
}

/// A `domain::merge_request` failure as the API answers it: each
/// [`RejectionKind`] its own code, anything else a storage or git failure.
/// `NotFound` is the merge request the path names, answered as
/// [`no_such_mr`] so a missing number reads the same on every endpoint.
fn domain_error(e: &anyhow::Error) -> ApiError {
    let Some(rejection) = Rejection::of(e) else {
        return ApiError::internal(e);
    };
    let message = rejection.to_string();
    match rejection.kind() {
        RejectionKind::NotFound => no_such_mr(),
        RejectionKind::Invalid => ApiError::new(ErrorCode::InvalidParameter, message),
        RejectionKind::NotAllowed => ApiError::new(ErrorCode::Forbidden, message),
        RejectionKind::WrongStatus => {
            ApiError::new(ErrorCode::InvalidState, message).with_hint("view the merge request for its current status")
        }
        RejectionKind::StaleHead => ApiError::new(ErrorCode::StaleHead, message)
            .with_hint("view the merge request again and review its current `head_sha`"),
        RejectionKind::Blocked => ApiError::new(ErrorCode::MergeBlocked, message),
        RejectionKind::Raced => edit_conflict(),
        RejectionKind::Archived => archived(),
    }
}

fn edit_conflict() -> ApiError {
    ApiError::new(
        ErrorCode::EditConflict,
        "the merge request or its branch changed while this request ran",
    )
    .with_hint("view it again and retry under a new Idempotency-Key")
}
