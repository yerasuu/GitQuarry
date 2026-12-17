//! `/_api/v1/merges/{list,view}/{namespace/name}` (kb #417): merge
//! requests for an agent or the `gq` CLI, over the same
//! `domain::merge_request` the web UI reads.
//!
//! The operation comes before the repo, as in `/code/<op>/`: a repo name
//! has any number of segments and the wildcard holding it must end the
//! path, so neither the number nor the action can follow it. The merge
//! request's number is `?number=` on every operation on one.
//!
//! Reads need `repo:read`. A token confined to paths in the repo gets
//! none: a merge request spans the tree.

mod read;

pub(super) use read::{list, view};

use super::auth::{ApiPrincipal, Area};
use super::error::{ApiError, ErrorCode};
use super::repos::{Target, target};
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::domain::merge_request::{Rejection, RejectionKind};
use crate::storage::merge_requests::{MergeRequestMeta, MrStatus, ReviewVerdict};
use crate::storage::uid::Uid;
use axum::extract::Path;
use axum::extract::rejection::PathRejection;
use axum::http::Uri;
use serde::Serialize;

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

#[derive(Debug, Clone, Copy, Serialize)]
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

/// One merge request as every endpoint here answers it; `view` adds to it.
/// `number` is `null` only in a dry run of a create.
#[derive(Debug, Serialize)]
struct MrBody {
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
    created_at: String,
    updated_at: String,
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
            created_at: mr.created_at,
            updated_at: mr.updated_at,
            merged_at: mr.merged_at,
            merged_by: mr.merged_by,
            merge_commit_sha: mr.merge_commit_sha,
        }
    }
}

/// A repo the request may act on, and the permission it acts with: the
/// lower of the owner's and the token's.
struct Gate {
    target: Target,
    permission: Permission,
}

impl Gate {
    /// Checks the repo, then the token's path list, so the answer never
    /// says more than the token may know: `not_found` for a repo it can't
    /// read, `forbidden` for the rest.
    async fn open(
        ctx: &AppContext,
        principal: &ApiPrincipal,
        repo: Result<Path<String>, PathRejection>,
    ) -> Result<Gate, ApiError> {
        let target = target(ctx, repo).await?;
        let uid = &target.resolved.uid;
        let permission = principal
            .require(ctx, Area::Repo, uid, &target.full_name, Permission::Reporter)
            .await?;
        principal.require_path(uid, "").map_err(|_| {
            ApiError::new(
                ErrorCode::Forbidden,
                "this token is confined to paths in this repo, and a merge request spans all of it",
            )
            .with_hint("use a token without a path list for this repo")
        })?;
        Ok(Gate { target, permission })
    }
}

/// `?number=`, required, a whole number from 1.
fn number(uri: &Uri) -> Result<u64, ApiError> {
    let raw = form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .filter(|(key, _)| key == "number")
        .last()
        .map(|(_, value)| value.into_owned());
    raw.as_deref()
        .and_then(|n| n.parse().ok())
        .filter(|n| *n >= 1)
        .ok_or_else(|| {
            ApiError::new(ErrorCode::InvalidParameter, "`number` must be a whole number from 1")
                .with_hint("pass the merge request's number as `?number=`, listed by the list endpoint")
        })
}

fn no_such_mr(number: u64) -> ApiError {
    ApiError::new(ErrorCode::NotFound, format!("no merge request #{number} in this repo"))
        .with_hint("list the repo's merge requests with the list endpoint")
}

fn invalid(field: &str, e: &anyhow::Error) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, format!("`{field}`: {e}"))
}

/// A `domain::merge_request` failure as the API answers it: each
/// [`RejectionKind`] its own code, anything else a storage or git failure.
fn domain_error(e: &anyhow::Error) -> ApiError {
    let Some(rejection) = Rejection::of(e) else {
        return ApiError::internal(e);
    };
    let message = rejection.to_string();
    match rejection.kind() {
        RejectionKind::NotFound => ApiError::new(ErrorCode::NotFound, message),
        RejectionKind::Invalid => ApiError::new(ErrorCode::InvalidParameter, message),
        RejectionKind::NotAllowed => ApiError::new(ErrorCode::Forbidden, message),
        RejectionKind::WrongStatus => {
            ApiError::new(ErrorCode::InvalidState, message).with_hint("view the merge request for its current status")
        }
        RejectionKind::StaleHead => ApiError::new(ErrorCode::StaleHead, message)
            .with_hint("view the merge request again and review its current `head_sha`"),
        RejectionKind::Blocked => ApiError::new(ErrorCode::MergeBlocked, message),
        RejectionKind::Raced => edit_conflict(),
    }
}

fn edit_conflict() -> ApiError {
    ApiError::new(
        ErrorCode::EditConflict,
        "the merge request or its branch changed while this request ran",
    )
    .with_hint("view it again and retry under a new Idempotency-Key")
}
