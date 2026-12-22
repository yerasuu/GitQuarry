use super::{IssueNumber, NoFields, answer, edit_conflict, expected_version, invalid};
use crate::api::auth::ApiPrincipal;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::RepoUid;
use crate::api::resource::{IfMatch, Operation};
use crate::api::tracker::{Gate, tracker_error};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::tracker_client;
use crate::validate;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_wire::tracker::{CreateIssueRequest, EditIssueRequest, IssueStatus, IssueSummary};
use serde::{Deserialize, Deserializer};
use std::sync::Arc;

/// Longer than any priority or kind id a repo defines; the tracker checks
/// the id against the repo's own list.
const MAX_CHOICE_LEN: usize = 64;

/// Longer than any username or label name; the tracker checks each one
/// against the repo.
const MAX_NAME_LEN: usize = 128;

fn text(field: &str, value: &str) -> Result<(), ApiError> {
    validate::validate_text_body(value).map_err(|e| invalid(field, &e))
}

/// A priority or kind id, `None` to clear it.
fn choice(field: &str, value: Option<String>) -> Result<Option<String>, ApiError> {
    match value {
        Some(id) if id.is_empty() || id.len() > MAX_CHOICE_LEN || id.contains(|c: char| c.is_control()) => {
            Err(ApiError::new(
                ErrorCode::InvalidParameter,
                format!("`{field}` must be one of the repo's ids, 1 to {MAX_CHOICE_LEN} bytes"),
            )
            .with_hint("`null` clears it"))
        }
        value => Ok(value),
    }
}

/// `names` as the comma-separated field [`EditIssueRequest`] takes, each
/// checked to be one name; `current` when not given.
fn csv(field: &str, names: Option<Vec<String>>, current: &[String]) -> Result<String, ApiError> {
    let Some(names) = names else {
        return Ok(current.join(","));
    };
    if let Some(bad) = names.iter().find(|n| {
        n.trim().is_empty() || n.len() > MAX_NAME_LEN || n.contains(',') || n.contains(|c: char| c.is_control())
    }) {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            format!("`{field}`: `{bad}` is not a name"),
        ));
    }
    Ok(names.join(","))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    title: String,
    #[serde(default)]
    body: String,
    priority: Option<String>,
    kind: Option<String>,
}

/// `POST /_api/v1/repos/{uid}/issues`: files an issue as the token's owner.
/// Answers `201` with the issue and its URL in `Location`.
pub(in crate::api) async fn create(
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
            let title = validate::validate_issue_title(&input.title).map_err(|e| invalid("title", &e))?;
            text("body", &input.body)?;
            let req = CreateIssueRequest {
                title,
                body: input.body,
                actor: gate.actor(principal).to_string(),
                priority: choice("priority", input.priority)?,
                kind: choice("kind", input.kind)?,
            };
            if mode == Mode::DryRun {
                let preview = IssueSummary {
                    title: req.title,
                    body: req.body,
                    author: req.actor,
                    priority: req.priority,
                    kind: req.kind,
                    ..IssueSummary::default()
                };
                return Ok(Json(gate.issue(headers, preview)).into_response());
            }
            let repo_uid = &gate.target.resolved.uid;
            let issue = tracker_client::create_issue(gate.link, repo_uid, &req)
                .await
                .map_err(|e| tracker_error(&e))?;
            let number = issue.number;
            gate.record(ctx, principal, "issue.create", &format!("#{number}"), None)
                .await;
            let location = format!("{}/repos/{repo_uid}/issues/{number}", crate::api::PREFIX);
            Ok((
                StatusCode::CREATED,
                [(header::LOCATION, location)],
                Json(gate.issue(headers, issue)),
            )
                .into_response())
        })
        .await;
    Ok(response)
}

/// Tells a field sent as `null` (`Some(None)`, clear it) from one left out
/// (`None`, keep it).
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<Option<T>>, D::Error> {
    Option::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditInput {
    title: Option<String>,
    /// `""` clears it.
    body: Option<String>,
    /// The whole list: `[]` clears it.
    labels: Option<Vec<String>>,
    /// Usernames. The whole list: `[]` clears it.
    assignees: Option<Vec<String>>,
    /// `null` takes the issue off its milestone.
    #[serde(default, deserialize_with = "present")]
    milestone: Option<Option<u64>>,
    #[serde(default, deserialize_with = "present")]
    priority: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    kind: Option<Option<String>>,
}

/// `PATCH /_api/v1/repos/{uid}/issues/{number}`: the fields given, the
/// rest left as stored. The tracker replaces every field of an issue in
/// one edit, so the write always names the version it was built on: the
/// one `If-Match` names, or else the one this request read.
pub(in crate::api) async fn edit(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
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
            let sent = expected_version(&if_match)?;
            let mut issue = gate.existing(number).await?;
            let read = issue.version.take();
            if sent.is_some() && read.is_some() && sent != read {
                return Err(edit_conflict());
            }
            if let Some(title) = input.title {
                issue.title = validate::validate_issue_title(&title).map_err(|e| invalid("title", &e))?;
            }
            if let Some(body) = input.body {
                text("body", &body)?;
                issue.body = body;
            }
            let labels_csv = csv("labels", input.labels, &issue.labels)?;
            let assignees_csv = csv("assignees", input.assignees, &issue.assignees)?;
            if let Some(milestone) = input.milestone {
                if milestone == Some(0) {
                    return Err(ApiError::new(
                        ErrorCode::InvalidParameter,
                        "`milestone` must be a milestone's number, from 1",
                    ));
                }
                issue.milestone = milestone;
            }
            if let Some(priority) = input.priority {
                issue.priority = choice("priority", priority)?;
            }
            if let Some(kind) = input.kind {
                issue.kind = choice("kind", kind)?;
            }
            if mode == Mode::DryRun {
                issue.labels = split(&labels_csv);
                issue.assignees = split(&assignees_csv);
                return Ok(Json(gate.issue(headers, issue)).into_response());
            }
            let req = EditIssueRequest {
                actor: gate.actor(principal).to_string(),
                title: issue.title,
                body: issue.body,
                labels_csv,
                assignees_csv,
                milestone: issue.milestone,
                priority: issue.priority,
                kind: issue.kind,
                expected_version: sent.or(read),
            };
            let written = tracker_client::edit_issue(gate.link, &gate.target.resolved.uid, number, &req)
                .await
                .map_err(|e| tracker_error(&e))?;
            if !written {
                return Err(edit_conflict());
            }
            gate.record(ctx, principal, "issue.edit", &format!("#{number}"), None)
                .await;
            current(gate, headers, number).await
        })
        .await;
    Ok(response)
}

fn split(csv: &str) -> Vec<String> {
    csv.split(',').filter(|n| !n.is_empty()).map(str::to_string).collect()
}

/// Issue `number` as stored now, as a read of it answers.
async fn current(gate: &Gate<'_>, headers: &HeaderMap, number: u64) -> Result<Response, ApiError> {
    let mut issue = gate.existing(number).await?;
    let version = issue.version.take();
    answer(StatusCode::OK, &gate.issue(headers, issue), version.as_deref())
}

/// Closes or reopens issue `number` as the token's owner, who the tracker
/// records as having closed it.
async fn set_status(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    (uid, number): (RepoUid, IssueNumber),
    headers: &HeaderMap,
    write: WriteRequest,
    status: IssueStatus,
) -> Result<Response, ApiError> {
    let gate = Gate::open(ctx, principal, uid, Operation::Write).await?;
    let number = number.get()?;
    let gate = &gate;
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            let actor = gate.actor(principal);
            if mode == Mode::DryRun {
                let mut issue = gate.existing(number).await?;
                issue.version = None;
                issue.status = status;
                (issue.closed_by, issue.closed_at) = match status {
                    IssueStatus::Closed => (Some(actor.to_string()), Some(gitquarry_wire::time::now_stamp())),
                    IssueStatus::Open => (None, None),
                };
                return Ok(Json(gate.issue(headers, issue)).into_response());
            }
            let repo_uid = &gate.target.resolved.uid;
            let (written, action) = match status {
                IssueStatus::Closed => (
                    tracker_client::close_issue(gate.link, repo_uid, number, actor).await,
                    "issue.close",
                ),
                IssueStatus::Open => (
                    tracker_client::reopen_issue(gate.link, repo_uid, number, actor).await,
                    "issue.reopen",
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

/// `POST /_api/v1/repos/{uid}/issues/{number}/close`.
pub(in crate::api) async fn close(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    set_status(&ctx, &principal, (uid, number), &headers, write, IssueStatus::Closed).await
}

/// `POST /_api/v1/repos/{uid}/issues/{number}/reopen`.
pub(in crate::api) async fn reopen(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    set_status(&ctx, &principal, (uid, number), &headers, write, IssueStatus::Open).await
}
