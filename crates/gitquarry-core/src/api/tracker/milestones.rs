//! `/_api/v1/repos/{uid}/milestones[/{number}[/<action>]]` (tracker plan
//! #531, G3): the repo's milestones through `gitquarry-tracker`.
//!
//! A milestone's `ETag` is the tracker's version of it, a hash of what an
//! edit replaces, and is held to as an issue's is (see [`super::issues`]).
//! Only an edit takes it: closing and reopening change the status alone.
//! The tracker has no way to delete a milestone, so neither has the API.

use super::issues::{NoFields, answer, edit_conflict, expected_version, invalid, present, segment};
use super::{Gate, tracker_error, wants_time};
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::{self, Page, PageRequest, PartialPage};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::RepoUid;
use crate::api::resource::{Id, IfMatch, Operation, Resource, Stamps};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::tracker_client;
use crate::validate;
use axum::Json;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use gitquarry_wire::tracker::{EditMilestoneRequest, MilestoneStatus, MilestoneSummaryDto};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::sync::Arc;

/// The tracker's own cap on a description.
const MAX_DESCRIPTION_LEN: usize = 16 * 1024;

/// Longer than any date the tracker accepts; it checks the day itself.
const MAX_DATE_LEN: usize = 32;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Open,
    Closed,
}

impl From<MilestoneStatus> for Status {
    fn from(status: MilestoneStatus) -> Self {
        match status {
            MilestoneStatus::Open => Status::Open,
            MilestoneStatus::Closed => Status::Closed,
        }
    }
}

/// One milestone's own fields, after the [`Resource`] envelope. `number`
/// is `null` only in a dry run of a create.
#[derive(Debug, Serialize)]
pub(in crate::api) struct MilestoneBody {
    number: Option<u64>,
    title: String,
    description: String,
    /// `YYYY-MM-DD`; `null` when it has none. A milestone older than the
    /// tracker's date check may hold other text here.
    due_date: Option<String>,
    start_date: Option<String>,
    overdue: bool,
    status: Status,
    open_issues: u32,
    closed_issues: u32,
    /// Minutes, on the issues counted above; the four only when [`wants_time`].
    time_spent: Option<u64>,
    time_estimate: Option<u64>,
    issues_without_time_estimate: Option<u32>,
    /// Whether something that can't be read is missing from the sums, or may be.
    time_partial: Option<bool>,
}

impl Gate<'_> {
    fn milestone(&self, headers: &HeaderMap, milestone: MilestoneSummaryDto) -> Resource<MilestoneBody> {
        let id = (milestone.number != 0).then(|| {
            let path = format!("/repos/{}/milestones/{}", self.target.resolved.uid, milestone.number);
            (Id::Number(milestone.number), path)
        });
        let stored = |stamp: &str| (!stamp.is_empty()).then(|| stamp.to_string());
        let stamps = Stamps {
            created: stored(&milestone.created_at),
            updated: stored(&milestone.updated_at),
        };
        let date = |day: String| (!day.is_empty()).then_some(day);
        let body = MilestoneBody {
            number: (milestone.number != 0).then_some(milestone.number),
            title: milestone.title,
            description: milestone.description,
            due_date: date(milestone.due_date),
            start_date: date(milestone.start_date),
            overdue: milestone.overdue,
            status: milestone.status.into(),
            open_issues: milestone.open_issues,
            closed_issues: milestone.closed_issues,
            time_spent: milestone.time.map(|time| time.spent),
            time_estimate: milestone.time.map(|time| time.estimated),
            issues_without_time_estimate: milestone.time.map(|time| time.without_estimate),
            time_partial: milestone.time.map(|time| time.partial),
        };
        Resource::new(headers, id, stamps, Some(self.permission), body)
    }

    /// Milestone `number` as stored now, with its version.
    ///
    /// # Errors
    ///
    /// `not_found` if the repo has no such milestone, and what
    /// [`tracker_error`] maps the call's failure to.
    async fn existing_milestone(&self, number: u64) -> Result<MilestoneSummaryDto, ApiError> {
        let uid = &self.target.resolved.uid;
        let found = if self.counts_confidential() {
            tracker_client::get_milestone_reconciled(self.link, uid, &self.viewer, number).await
        } else {
            tracker_client::get_milestone(self.link, uid, &self.viewer, number).await
        };
        found.map_err(|e| tracker_error(&e))?.ok_or_else(no_such_milestone)
    }

    /// Whether the answer may count issues that the stored counters leave out,
    /// which takes reading every issue. For anybody else the stored ones are
    /// right, and cost one read.
    fn counts_confidential(&self) -> bool {
        self.viewer.uid().is_some()
    }
}

/// The `{number}` segment of a milestone path: a whole number from 1,
/// written as `u64` displays it.
pub(in crate::api) struct MilestoneNumber(Option<u64>);

impl MilestoneNumber {
    fn get(self) -> Result<u64, ApiError> {
        self.0.ok_or_else(no_such_milestone)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for MilestoneNumber {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let canonical = |raw: &str| raw.parse::<u64>().is_ok_and(|n| n >= 1 && n.to_string() == raw);
        let number = segment(parts, state, "number", canonical).await;
        Ok(MilestoneNumber(number.and_then(|raw| raw.parse().ok())))
    }
}

fn no_such_milestone() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such milestone in this repo")
        .with_hint("list the repo's milestones with `GET /_api/v1/repos/{uid}/milestones`")
}

fn description(value: &str) -> Result<(), ApiError> {
    if value.len() > MAX_DESCRIPTION_LEN {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            format!("`description` is longer than {MAX_DESCRIPTION_LEN} bytes"),
        ));
    }
    validate::validate_text_body(value).map_err(|e| invalid("description", &e))
}

/// A date as the tracker's fields take it: empty for none. The tracker
/// checks that it is a real `YYYY-MM-DD` day.
fn date(field: &str, value: Option<String>) -> Result<String, ApiError> {
    let value = value.unwrap_or_default();
    if value.len() > MAX_DATE_LEN || value.contains(|c: char| c.is_control()) {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            format!("`{field}` must be a day written `YYYY-MM-DD`"),
        ));
    }
    Ok(value)
}

/// `GET /_api/v1/repos/{uid}/milestones[?status=]`: one page of the repo's
/// milestones, the soonest due first, undated ones last. `status` is
/// `open` when absent. One that can't be parsed is counted in `unreadable`.
pub(in crate::api) async fn list_milestones(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    page: PageRequest,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, ApiError> {
    let mut wanted = Some(MilestoneStatus::Open);
    let mut scope_status = "open";
    for (key, value) in form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()) {
        if key != "status" {
            continue;
        }
        (wanted, scope_status) = match value.as_ref() {
            "" | "open" => (Some(MilestoneStatus::Open), "open"),
            "closed" => (Some(MilestoneStatus::Closed), "closed"),
            "all" => (None, "all"),
            _ => {
                return Err(ApiError::new(
                    ErrorCode::InvalidParameter,
                    "`status` must be `open`, `closed` or `all`",
                )
                .with_hint("omit it for `open`"));
            }
        };
    }
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    let repo_uid = &gate.target.resolved.uid;
    let scope = format!("milestones.list:{}:{repo_uid}:{scope_status}", principal.token().uid);
    let skip = page
        .position(&ctx.cipher, &scope)?
        .map(|p| {
            p.parse::<usize>().map_err(|_| {
                ApiError::new(ErrorCode::InvalidCursor, "the cursor is not valid for this listing")
                    .with_hint("pass back `next_cursor` from the previous page unchanged")
            })
        })
        .transpose()?
        .unwrap_or(0);
    let listed = if gate.counts_confidential() {
        tracker_client::list_milestones_reconciled(gate.link, repo_uid, &gate.viewer).await
    } else {
        tracker_client::list_milestones(gate.link, repo_uid, &gate.viewer).await
    };
    let listed = listed.map_err(|e| tracker_error(&e))?;
    let mut milestones = listed.items;
    milestones.retain(|m| wanted.is_none_or(|status| m.status == status));
    let total = milestones.len();
    let end = skip.saturating_add(page.limit()).min(total);
    let items = milestones
        .into_iter()
        .skip(skip)
        .take(page.limit())
        .map(|m| gate.milestone(&headers, m))
        .collect();
    let next_cursor = (end < total)
        .then(|| cursor::seal(&ctx.cipher, &scope, &end.to_string()))
        .transpose()?;
    Ok(Json(PartialPage {
        page: Page { items, next_cursor },
        unreadable: listed.unreadable,
    })
    .into_response())
}

/// `GET /_api/v1/repos/{uid}/milestones/{number}`: one milestone, with the
/// `ETag` that `If-Match` on its `PATCH` takes back.
pub(in crate::api) async fn view_milestone(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: MilestoneNumber,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response, ApiError> {
    let with_time = wants_time(&uri)?;
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    let number = number.get()?;
    if !with_time {
        return current(&gate, &headers, number).await;
    }
    let found =
        tracker_client::get_milestone_with_time(gate.link, &gate.target.resolved.uid, &gate.viewer, number).await;
    let milestone = found.map_err(|e| tracker_error(&e))?.ok_or_else(no_such_milestone)?;
    found_milestone(&gate, &headers, milestone)
}

/// Milestone `number` as stored now, as a read of it answers.
async fn current(gate: &Gate<'_>, headers: &HeaderMap, number: u64) -> Result<Response, ApiError> {
    found_milestone(gate, headers, gate.existing_milestone(number).await?)
}

fn found_milestone(
    gate: &Gate<'_>,
    headers: &HeaderMap,
    mut milestone: MilestoneSummaryDto,
) -> Result<Response, ApiError> {
    let version = milestone.version.take();
    answer(StatusCode::OK, &gate.milestone(headers, milestone), version.as_deref())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    title: String,
    #[serde(default)]
    description: String,
    due_date: Option<String>,
    start_date: Option<String>,
}

/// `POST /_api/v1/repos/{uid}/milestones`: opens a milestone. Answers `201`
/// with it and its URL in `Location`.
pub(in crate::api) async fn create_milestone(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Write).await?;
    let (ctx, principal, gate, headers) = (&ctx, &principal, &gate, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: CreateInput = parse(&body)?;
            gate.target.require_unarchived()?;
            let title = validate::validate_issue_title(&input.title).map_err(|e| invalid("title", &e))?;
            description(&input.description)?;
            let due_date = date("due_date", input.due_date)?;
            let start_date = date("start_date", input.start_date)?;
            if mode == Mode::DryRun {
                let preview = MilestoneSummaryDto {
                    title,
                    description: input.description,
                    due_date,
                    start_date,
                    ..MilestoneSummaryDto::default()
                };
                return Ok(Json(gate.milestone(headers, preview)).into_response());
            }
            let repo_uid = &gate.target.resolved.uid;
            let milestone = tracker_client::create_milestone(
                gate.link,
                repo_uid,
                &gate.viewer,
                &title,
                &input.description,
                &due_date,
                &start_date,
            )
            .await
            .map_err(|e| tracker_error(&e))?;
            let number = milestone.number;
            gate.record(ctx, principal, "milestone.create", &format!("#{number}"), None)
                .await;
            let location = format!("{}/repos/{repo_uid}/milestones/{number}", crate::api::PREFIX);
            Ok((
                StatusCode::CREATED,
                [(header::LOCATION, location)],
                Json(gate.milestone(headers, milestone)),
            )
                .into_response())
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditInput {
    title: Option<String>,
    /// `""` clears it.
    description: Option<String>,
    /// `null` clears it.
    #[serde(default, deserialize_with = "present")]
    due_date: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    start_date: Option<Option<String>>,
}

/// `PATCH /_api/v1/repos/{uid}/milestones/{number}`: the fields given, the
/// rest left as stored, held to the version `If-Match` names or else the
/// one this request read.
pub(in crate::api) async fn edit_milestone(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: MilestoneNumber,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Write).await?;
    let number = number.get()?;
    let (ctx, principal, gate, headers) = (&ctx, &principal, &gate, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: EditInput = parse(&body)?;
            gate.target.require_unarchived()?;
            let sent = expected_version(if_match.sent())?;
            let mut milestone = gate.existing_milestone(number).await?;
            let read = milestone.version.take();
            if sent.is_some() && read.is_some() && sent != read {
                return Err(edit_conflict());
            }
            if let Some(title) = input.title {
                milestone.title = validate::validate_issue_title(&title).map_err(|e| invalid("title", &e))?;
            }
            if let Some(text) = input.description {
                description(&text)?;
                milestone.description = text;
            }
            if let Some(due_date) = input.due_date {
                milestone.due_date = date("due_date", due_date)?;
            }
            if let Some(start_date) = input.start_date {
                milestone.start_date = date("start_date", start_date)?;
            }
            if mode == Mode::DryRun {
                return Ok(Json(gate.milestone(headers, milestone)).into_response());
            }
            let req = EditMilestoneRequest {
                title: milestone.title,
                description: milestone.description,
                due_date: milestone.due_date,
                start_date: milestone.start_date,
                expected_version: sent.or(read),
            };
            let written =
                tracker_client::edit_milestone(gate.link, &gate.target.resolved.uid, &gate.viewer, number, &req)
                    .await
                    .map_err(|e| tracker_error(&e))?;
            if !written {
                return Err(edit_conflict());
            }
            gate.record(ctx, principal, "milestone.edit", &format!("#{number}"), None)
                .await;
            current(gate, headers, number).await
        })
        .await;
    Ok(response)
}

/// Closes or reopens milestone `number`. The tracker refuses a milestone
/// that is already in the status asked for as `invalid_parameter`.
async fn set_status(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    (uid, number): (RepoUid, MilestoneNumber),
    headers: &HeaderMap,
    write: WriteRequest,
    status: MilestoneStatus,
) -> Result<Response, ApiError> {
    let gate = Gate::open(ctx, principal, uid, Operation::Write).await?;
    let number = number.get()?;
    let gate = &gate;
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            gate.target.require_unarchived()?;
            if mode == Mode::DryRun {
                let mut milestone = gate.existing_milestone(number).await?;
                if milestone.status == status {
                    return Err(ApiError::new(
                        ErrorCode::InvalidParameter,
                        "the milestone is already in that status",
                    ));
                }
                milestone.version = None;
                milestone.status = status;
                return Ok(Json(gate.milestone(headers, milestone)).into_response());
            }
            let repo_uid = &gate.target.resolved.uid;
            let (written, action) = match status {
                MilestoneStatus::Closed => (
                    tracker_client::close_milestone(gate.link, repo_uid, &gate.viewer, number).await,
                    "milestone.close",
                ),
                MilestoneStatus::Open => (
                    tracker_client::reopen_milestone(gate.link, repo_uid, &gate.viewer, number).await,
                    "milestone.reopen",
                ),
            };
            if !written.map_err(|e| tracker_error(&e))? {
                return Err(edit_conflict());
            }
            gate.record(ctx, principal, action, &format!("#{number}"), None).await;
            current(gate, headers, number).await
        })
        .await;
    Ok(response)
}

/// `POST /_api/v1/repos/{uid}/milestones/{number}/close`.
pub(in crate::api) async fn close_milestone(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: MilestoneNumber,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    set_status(
        &ctx,
        &principal,
        (uid, number),
        &headers,
        write,
        MilestoneStatus::Closed,
    )
    .await
}

/// `POST /_api/v1/repos/{uid}/milestones/{number}/reopen`.
pub(in crate::api) async fn reopen_milestone(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: MilestoneNumber,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    set_status(&ctx, &principal, (uid, number), &headers, write, MilestoneStatus::Open).await
}
