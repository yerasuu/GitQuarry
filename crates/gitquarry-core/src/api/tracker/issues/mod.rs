//! `/_api/v1/repos/{uid}/issues[/{number}[/<action>]]` (tracker plan #531,
//! G2): the repo's issues and their comments, read and written through
//! `gitquarry-tracker`.
//!
//! An issue's `ETag` is the tracker's own version of it, not a hash of the
//! answer: `If-Match` on a `PATCH` goes to the tracker as the version the
//! edit expects, and the tracker refuses a stale one in the same write that
//! would have applied it, so a lost update can't slip in between a check
//! here and the write there. That refusal is `edit_conflict`, as every
//! tracker conflict is (see [`super::tracker_error`]); `precondition_failed`
//! is only for a tag this server never issued.
//!
//! The version of a confidential issue also covers its thread for a token that may
//! make it public, which takes an `If-Match` and is held to all of it. Every other
//! edit is held to the issue's own half, here as in the tracker.

mod batch;
mod comments;
mod merges;
mod preview;
mod questions;
mod read;
mod related;
mod subscription;
mod time;
mod timeline;
mod write;

pub(in crate::api) use batch::{MAX_OPERATIONS, batch};
pub(in crate::api) use comments::{add_comment, delete_comment, edit_comment, list_comments};
pub(in crate::api) use merges::list_merges;
pub(in crate::api) use questions::{
    answer_question, ask_question, list_questions, list_repo_questions, reassign_question, withdraw_question,
};
pub(in crate::api) use read::{kinds, list, view};
pub(in crate::api) use related::{edit_related, list_related};
pub(in crate::api) use subscription::{set_subscription, view_subscription};
pub(in crate::api) use time::{delete_time, edit_time, list_time, log_time};
pub(in crate::api) use timeline::timeline;
pub(in crate::api) use write::{close, create, edit, reopen};

use super::Gate;
use crate::api::auth::ApiPrincipal;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::resource::{Id, Resource, Stamps};
use crate::app::AppContext;
use axum::Json;
use axum::extract::{FromRequestParts, RawPathParams};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gitquarry_wire::tracker::{
    CloseReasonDto, IssueCommentDto, IssueStatus, IssueSummary, IssueTimeDto, version_without_thread,
};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::convert::Infallible;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::api) enum Status {
    Open,
    Closed,
}

impl From<IssueStatus> for Status {
    fn from(status: IssueStatus) -> Self {
        match status {
            IssueStatus::Open => Status::Open,
            IssueStatus::Closed => Status::Closed,
        }
    }
}

/// Why a closed issue is closed. `unknown` is a reason a newer tracker
/// records that this server can't name yet.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CloseReason {
    Manual,
    MergeRequest {
        /// `None` for a token that can't read the repo's merge requests.
        #[serde(skip_serializing_if = "Option::is_none")]
        number: Option<u64>,
    },
    Unknown,
}

impl From<CloseReasonDto> for CloseReason {
    fn from(reason: CloseReasonDto) -> Self {
        match reason {
            CloseReasonDto::Manual => CloseReason::Manual,
            CloseReasonDto::MergeRequest { number } => CloseReason::MergeRequest { number: Some(number) },
            CloseReasonDto::Unknown => CloseReason::Unknown,
        }
    }
}

/// One issue's own fields, after the [`Resource`] envelope, which carries
/// its `created_at` and `updated_at`. `number` is `null` only in a dry run
/// of a create.
#[derive(Debug, Serialize)]
pub(in crate::api) struct IssueBody {
    number: Option<u64>,
    title: String,
    body: String,
    status: Status,
    /// The workflow state's id; may name one the repo has since deleted.
    state: String,
    author: String,
    assignees: Vec<String>,
    labels: Vec<String>,
    milestone: Option<u64>,
    parent: Option<u64>,
    blocks: Vec<u64>,
    blocked_by: Vec<u64>,
    estimate: Option<u32>,
    /// Minutes.
    time_estimate: Option<u32>,
    /// Minutes, by everybody; only when [`super::wants_time`], as the next.
    time_spent: Option<u64>,
    /// Whether an entry that can't be read is missing from `time_spent`.
    time_partial: Option<bool>,
    priority: Option<String>,
    kind: Option<String>,
    closed_by: Option<String>,
    closed_at: Option<String>,
    close_reason: Option<CloseReason>,
    /// Read-only here: locking is the web UI's, for a developer of the repo.
    locked: bool,
    /// Read-only here, as [`Self::locked`].
    pinned: bool,
    confidential: bool,
}

impl IssueBody {
    /// Takes out the number of the merge request that closed the issue.
    fn withhold_merge_request(&mut self) {
        if let Some(CloseReason::MergeRequest { number }) = &mut self.close_reason {
            *number = None;
        }
        // A close by hand records a username, which may look like `!N` too.
        if !matches!(self.close_reason, Some(CloseReason::Manual)) {
            self.closed_by
                .take_if(|by| by.strip_prefix('!').is_some_and(|number| number.parse::<u64>().is_ok()));
        }
    }
}

impl From<IssueSummary> for IssueBody {
    fn from(issue: IssueSummary) -> Self {
        IssueBody {
            number: (issue.number != 0).then_some(issue.number),
            title: issue.title,
            body: issue.body,
            status: issue.status.into(),
            state: issue.state,
            author: issue.author,
            assignees: issue.assignees,
            labels: issue.labels,
            milestone: issue.milestone,
            parent: issue.parent,
            blocks: issue.blocks,
            blocked_by: issue.blocked_by,
            estimate: issue.estimate,
            time_estimate: issue.time_estimate,
            time_spent: None,
            time_partial: None,
            priority: issue.priority,
            kind: issue.kind,
            closed_by: issue.closed_by,
            closed_at: issue.closed_at,
            close_reason: issue.close_reason.map(CloseReason::from),
            locked: issue.locked,
            pinned: issue.pinned,
            confidential: issue.confidential,
        }
    }
}

impl Gate<'_> {
    /// `issue` in the [`Resource`] envelope, as every endpoint here answers
    /// one issue.
    fn issue(&self, headers: &HeaderMap, issue: IssueSummary) -> Resource<IssueBody> {
        self.issue_with_time(headers, issue, None)
    }

    fn issue_with_time(
        &self,
        headers: &HeaderMap,
        issue: IssueSummary,
        time: Option<&IssueTimeDto>,
    ) -> Resource<IssueBody> {
        let id = (issue.number != 0).then(|| {
            let path = format!("/repos/{}/issues/{}", self.target.resolved.uid, issue.number);
            (Id::Number(issue.number), path)
        });
        let stored = |stamp: &str| (!stamp.is_empty()).then(|| stamp.to_string());
        let stamps = Stamps {
            created: stored(&issue.created_at),
            updated: stored(&issue.updated_at),
        };
        let mut body = IssueBody::from(issue);
        if !self.reads_merge_requests {
            body.withhold_merge_request();
        }
        body.time_spent = time.map(|time| time.spent);
        body.time_partial = time.map(|time| time.unreadable > 0);
        Resource::new(headers, id, stamps, Some(self.permission), body)
    }

    /// Issue `number` as stored now, with its version.
    ///
    /// # Errors
    ///
    /// `not_found` if the repo has no such issue, and what
    /// [`super::tracker_error`] maps the call's failure to.
    async fn existing(&self, number: u64) -> Result<IssueSummary, ApiError> {
        crate::tracker_client::get_issue(self.link, &self.target.resolved.uid, &self.viewer, number)
            .await
            .map_err(|e| super::tracker_error(&e))?
            .ok_or_else(no_such_issue)
    }
}

/// One issue write's surroundings once its gate is open, so the single
/// endpoint and an item of [`batch`] run the same code, audit included.
#[derive(Clone, Copy)]
struct Writer<'a> {
    ctx: &'a AppContext,
    principal: &'a ApiPrincipal,
    gate: &'a Gate<'a>,
    /// The request's, from which answers build their URLs.
    headers: &'a HeaderMap,
}

/// The issues that a dry run says it would have written, as it would have left
/// them, for the operations of a batch that come after. Empty for a real write,
/// which finds them stored.
#[derive(Default)]
struct Previewed {
    by_number: BTreeMap<u64, IssueSummary>,
    /// Those a `create` would file, in order. No operation can name one, as it
    /// has no number yet, but it counts among its parent's children.
    filed: Vec<IssueSummary>,
}

impl Previewed {
    /// Issue `number` as the operations before this one leave it, held to
    /// version `sent` when given. It has no version if one of them wrote it.
    ///
    /// # Errors
    ///
    /// `edit_conflict` if `sent` isn't its version, which no version sent is
    /// once an operation before has written it, and as [`Gate::existing`].
    async fn issue(&self, gate: &Gate<'_>, number: u64, sent: Option<&str>) -> Result<IssueSummary, ApiError> {
        if let Some(issue) = self.by_number.get(&number) {
            return match sent {
                Some(_) => Err(edit_conflict()),
                None => Ok(issue.clone()),
            };
        }
        let issue = gate.existing(number).await?;
        let current = issue.version.as_deref();
        if sent.is_some()
            && current.is_some()
            && sent.map(version_without_thread) != current.map(version_without_thread)
        {
            return Err(edit_conflict());
        }
        Ok(issue)
    }

    fn keep(&mut self, issue: &IssueSummary) {
        self.by_number.insert(issue.number, issue.clone());
    }
}

/// `body` as JSON, with `version` as its `ETag` when the tracker gave one.
pub(super) fn answer<T: Serialize>(status: StatusCode, body: &T, version: Option<&str>) -> Result<Response, ApiError> {
    let mut response = (status, Json(body)).into_response();
    if let Some(version) = version {
        let tag = HeaderValue::from_str(&etag(version)).map_err(|e| ApiError::internal(&anyhow::Error::new(e)))?;
        response.headers_mut().insert(header::ETAG, tag);
    }
    Ok(response)
}

/// The tracker's version as an entity tag. It is opaque and may hold any
/// byte the tracker likes, a `"` included, which a tag can't, so it is
/// carried encoded.
fn etag(version: &str) -> String {
    format!("\"{}\"", URL_SAFE_NO_PAD.encode(version))
}

/// The version `If-Match` (or a batch item's `if_match`) names, for the tracker to hold the write to;
/// `None` when it names none (absent or `*`), so the write applies to the
/// version the request reads.
///
/// # Errors
///
/// `invalid_parameter` for a list of tags, since the tracker checks one;
/// `precondition_failed` for a tag this server didn't issue, which matches
/// no version.
pub(super) fn expected_version(if_match: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(raw) = if_match.map(str::trim) else {
        return Ok(None);
    };
    if raw == "*" {
        return Ok(None);
    }
    if raw.contains(',') {
        return Err(
            ApiError::new(ErrorCode::InvalidParameter, "`If-Match` must name one version here")
                .with_hint("send back the one `ETag` the read answered"),
        );
    }
    raw.strip_prefix('"')
        .and_then(|tag| tag.strip_suffix('"'))
        .and_then(|tag| URL_SAFE_NO_PAD.decode(tag).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .filter(|version| !version.is_empty())
        .map(Some)
        .ok_or_else(|| {
            ApiError::new(
                ErrorCode::PreconditionFailed,
                "`If-Match` names no version of this resource; nothing was written",
            )
            .with_hint("send back the `ETag` a GET answered, quotes included")
        })
}

/// One comment as the API answers it. `id` is `null` only in the dry run of
/// adding it, which stores none; `etag` is what `If-Match` takes to edit it.
#[derive(Debug, Serialize)]
pub(in crate::api) struct CommentBody {
    id: Option<String>,
    author: String,
    body: String,
    created_at: String,
    etag: Option<String>,
}

impl From<IssueCommentDto> for CommentBody {
    fn from(comment: IssueCommentDto) -> Self {
        CommentBody {
            id: Some(comment.id),
            author: comment.author,
            body: comment.body,
            created_at: comment.created_at,
            etag: comment.version.as_deref().map(etag),
        }
    }
}

/// A named segment of the path, `None` unless `accept` takes it raw. Never
/// a rejection: a malformed segment is answered as a missing issue or
/// comment, and only once the handler has checked the repo and the token.
pub(super) async fn segment<S: Send + Sync>(
    parts: &mut Parts,
    state: &S,
    name: &str,
    accept: impl Fn(&str) -> bool,
) -> Option<String> {
    let params = RawPathParams::from_request_parts(parts, state).await.ok()?;
    params
        .iter()
        .find(|(param, _)| *param == name)
        .map(|(_, raw)| raw)
        .filter(|raw| accept(raw))
        .map(str::to_string)
}

/// The `{number}` segment of an issue path: a whole number from 1, written
/// as `u64` displays it.
pub(in crate::api) struct IssueNumber(Option<u64>);

impl IssueNumber {
    fn get(self) -> Result<u64, ApiError> {
        self.0.ok_or_else(no_such_issue)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for IssueNumber {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let canonical = |raw: &str| raw.parse::<u64>().is_ok_and(|n| n >= 1 && n.to_string() == raw);
        let number = segment(parts, state, "number", canonical).await;
        Ok(IssueNumber(number.and_then(|raw| raw.parse().ok())))
    }
}

/// The `{comment_id}` segment, held to the shape the tracker mints, since
/// the tracker itself doesn't check the id it is sent.
pub(in crate::api) struct CommentId(Option<String>);

impl CommentId {
    fn get(self) -> Result<String, ApiError> {
        self.0.ok_or_else(no_such_comment)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for CommentId {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let valid = |raw: &str| crate::validate::validate_issue_comment_id(raw).is_ok();
        Ok(CommentId(segment(parts, state, "comment_id", valid).await))
    }
}

/// The one answer for an issue number that names none, malformed or
/// missing alike.
fn no_such_issue() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such issue in this repo")
        .with_hint("list the repo's issues with `GET /_api/v1/repos/{uid}/issues`")
}

fn no_such_comment() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such comment on this issue")
        .with_hint("list the issue's comments with `GET /_api/v1/repos/{uid}/issues/{number}/comments`")
}

/// The body of an action that takes none: empty or `{}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NoFields {}

pub(super) fn edit_conflict() -> ApiError {
    ApiError::new(
        ErrorCode::EditConflict,
        "it changed since the version this write was made against; nothing was written",
    )
    .with_hint("read it again for its new `ETag` and retry under a new Idempotency-Key")
}

pub(super) fn invalid(field: &str, e: &anyhow::Error) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, format!("`{field}`: {e}"))
}

/// Tells a field sent as `null` (`Some(None)`, clear it) from one left out
/// (`None`, keep it).
pub(super) fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<Option<T>>, D::Error> {
    Option::deserialize(d).map(Some)
}
