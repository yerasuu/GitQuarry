use super::preview::{check_create, check_edit};
use super::{IssueNumber, NoFields, Previewed, Writer, answer, edit_conflict, expected_version, invalid, present};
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
use gitquarry_i18n::Locale;
use gitquarry_wire::tracker::{
    CloseReasonDto, CreateIssueRequest, EditIssueRequest, IssueStatus, IssueSummary, MAX_ISSUE_ESTIMATE,
    MAX_ISSUE_TIME_ESTIMATE, ParentChange, TimeEstimateChange,
};
use serde::Deserialize;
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

/// A parent's number, `None` for no parent.
fn parent(value: Option<u64>) -> Result<Option<u64>, ApiError> {
    if value == Some(0) {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            "`parent` must be an issue's number, from 1",
        )
        .with_hint("`null` clears it"));
    }
    Ok(value)
}

/// Minutes, `None` for no estimate.
fn time_estimate(value: Option<u32>) -> Result<Option<u32>, ApiError> {
    if value.is_some_and(|minutes| !(1..=MAX_ISSUE_TIME_ESTIMATE).contains(&minutes)) {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            format!("`time_estimate` must be from 1 to {MAX_ISSUE_TIME_ESTIMATE} minutes"),
        )
        .with_hint("`null` clears it"));
    }
    Ok(value)
}

fn check_name(field: &str, name: &str) -> Result<(), ApiError> {
    if name.trim().is_empty()
        || name.len() > MAX_NAME_LEN
        || name.contains(',')
        || name.contains(|c: char| c.is_control())
    {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            format!("`{field}`: `{name}` is not a name"),
        ));
    }
    Ok(())
}

/// `names`, each checked to be one name and kept once, as the tracker files
/// them.
fn names(field: &str, names: Vec<String>) -> Result<Vec<String>, ApiError> {
    let mut kept = Vec::with_capacity(names.len());
    for name in names {
        check_name(field, &name)?;
        // As an edit, which the tracker trims.
        let name = name.trim().to_string();
        if !kept.contains(&name) {
            kept.push(name);
        }
    }
    Ok(kept)
}

/// A milestone's number, `None` for none.
fn milestone(value: Option<u64>) -> Result<Option<u64>, ApiError> {
    if value == Some(0) {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            "`milestone` must be a milestone's number, from 1",
        ));
    }
    Ok(value)
}

/// `names` as the comma-separated field [`EditIssueRequest`] takes, each
/// checked to be one name; `current` when not given.
fn csv(field: &str, names: Option<Vec<String>>, current: &[String]) -> Result<String, ApiError> {
    let Some(names) = names else {
        return Ok(current.join(","));
    };
    names.iter().try_for_each(|name| check_name(field, name))?;
    Ok(names.join(","))
}

/// Refuses a token that couldn't read the confidential issues of the repo that
/// it would make. Says so, as there is nothing hidden from it to give away.
fn check_may_mark(gate: &Gate<'_>) -> Result<(), ApiError> {
    if gate.viewer.sees_confidential() {
        return Ok(());
    }
    Err(ApiError::new(
        ErrorCode::Forbidden,
        "making an issue confidential needs the `confidential_issues:write` permission",
    )
    .with_hint("use a token with `issues:write` and `confidential_issues:write`"))
}

/// Refuses to make a confidential issue public unless `sent` is what this request
/// `read`, its thread included: what a token never read it can't mean to publish.
/// The tracker checks it again in the write.
fn check_confirmed(sent: Option<&str>, read: Option<&str>) -> Result<(), ApiError> {
    if sent.is_none() {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            "making a confidential issue public takes the `ETag` of what it publishes",
        )
        .with_hint("read the issue, then its comments, questions and timeline, and send the issue's `ETag` in `If-Match`, or `if_match` in a batch"));
    }
    if sent != read {
        return Err(edit_conflict());
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateInput {
    title: String,
    #[serde(default)]
    body: String,
    priority: Option<String>,
    kind: Option<String>,
    parent: Option<u64>,
    #[serde(default)]
    labels: Vec<String>,
    /// Usernames.
    #[serde(default)]
    assignees: Vec<String>,
    milestone: Option<u64>,
    estimate: Option<u32>,
    #[serde(default)]
    confidential: bool,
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
    let w = Writer {
        ctx: &ctx,
        principal: &principal,
        gate: &gate,
        headers: &headers,
    };
    let response = write
        .run(w.ctx, w.principal, |mode, body| async move {
            let input = parse(&body)?;
            w.gate.target.require_unarchived()?;
            create_issue(w, mode, input, &mut Previewed::default()).await
        })
        .await;
    Ok(response)
}

/// Files the issue of `input` in one write. A dry run checks its parent as
/// `earlier` has it, and leaves there the issue it would file.
pub(super) async fn create_issue(
    w: Writer<'_>,
    mode: Mode,
    input: CreateInput,
    earlier: &mut Previewed,
) -> Result<Response, ApiError> {
    let Writer {
        ctx,
        principal,
        gate,
        headers,
    } = w;
    let title = validate::validate_issue_title(&input.title).map_err(|e| invalid("title", &e))?;
    text("body", &input.body)?;
    let labels = names("labels", input.labels)?;
    let assignees = names("assignees", input.assignees)?;
    if input.estimate.is_some_and(|points| points > MAX_ISSUE_ESTIMATE) {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            format!("`estimate` must be from 0 to {MAX_ISSUE_ESTIMATE}"),
        ));
    }
    let req = CreateIssueRequest {
        title,
        body: input.body,
        actor: gate.actor(principal).to_string(),
        actor_uid: Some(principal.user().uid.clone()),
        priority: choice("priority", input.priority)?,
        kind: choice("kind", input.kind)?,
        parent: parent(input.parent)?,
        labels,
        assignees,
        milestone: milestone(input.milestone)?,
        estimate: input.estimate,
        confidential: input.confidential,
    };
    if req.confidential {
        check_may_mark(gate)?;
    }
    if mode == Mode::DryRun {
        let preview = IssueSummary {
            title: req.title,
            body: req.body,
            author: req.actor,
            priority: req.priority,
            kind: req.kind,
            parent: req.parent,
            labels: req.labels,
            assignees: req.assignees,
            milestone: req.milestone,
            estimate: req.estimate,
            confidential: req.confidential,
            ..IssueSummary::default()
        };
        check_create(ctx, gate, &preview, earlier).await?;
        earlier.filed.push(preview.clone());
        return Ok(Json(gate.issue(headers, preview)).into_response());
    }
    let repo_uid = &gate.target.resolved.uid;
    let send = || tracker_client::create_issue(gate.link, repo_uid, &gate.viewer, &req);
    let issue = tracker_client::admitting_confidential(ctx, send)
        .await
        .map_err(|e| tracker_error(&e))?;
    let number = issue.number;
    let parent = req.parent.map(|parent| format!("parent #{parent}"));
    let confidential = req.confidential.then(|| "confidential".to_string());
    let detail: Vec<String> = parent.into_iter().chain(confidential).collect();
    let detail = (!detail.is_empty()).then(|| detail.join(", "));
    gate.record(ctx, principal, "issue.create", &format!("#{number}"), detail)
        .await;
    let location = format!("{}/repos/{repo_uid}/issues/{number}", crate::api::PREFIX);
    Ok((
        StatusCode::CREATED,
        [(header::LOCATION, location)],
        Json(gate.issue(headers, issue)),
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EditInput {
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
    /// `null` takes the issue out from under its parent.
    #[serde(default, deserialize_with = "present")]
    parent: Option<Option<u64>>,
    /// In minutes; `null` clears it.
    #[serde(default, deserialize_with = "present")]
    time_estimate: Option<Option<u32>>,
    confidential: Option<bool>,
}

/// `PATCH /_api/v1/repos/{uid}/issues/{number}`: the fields given, the
/// rest left as stored. The tracker replaces every field of an issue in
/// one edit, so the write always names the version it was built on: the
/// one `If-Match` names, or else the one this request read. Making a
/// confidential issue public takes the former.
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
    let w = Writer {
        ctx: &ctx,
        principal: &principal,
        gate: &gate,
        headers: &headers,
    };
    let response = write
        .run(w.ctx, w.principal, |mode, body| async move {
            let input = parse(&body)?;
            w.gate.target.require_unarchived()?;
            let sent = expected_version(if_match.sent())?;
            edit_issue(w, mode, number, sent, input, &mut Previewed::default()).await
        })
        .await;
    Ok(response)
}

/// Edits issue `number` to `input`, held to version `sent` when given and
/// else to the version read here. A dry run starts from what `earlier` has of
/// it, and leaves its own result there.
pub(super) async fn edit_issue(
    w: Writer<'_>,
    mode: Mode,
    number: u64,
    sent: Option<String>,
    input: EditInput,
    earlier: &mut Previewed,
) -> Result<Response, ApiError> {
    let Writer {
        ctx,
        principal,
        gate,
        headers,
    } = w;
    let stored = earlier.issue(gate, number, sent.as_deref()).await?;
    let mut issue = stored.clone();
    let read = issue.version.take();
    if let Some(title) = input.title {
        issue.title = validate::validate_issue_title(&title).map_err(|e| invalid("title", &e))?;
    }
    if let Some(body) = input.body {
        text("body", &body)?;
        issue.body = body;
    }
    let labels_csv = csv("labels", input.labels, &issue.labels)?;
    let assignees_csv = csv("assignees", input.assignees, &issue.assignees)?;
    if let Some(number) = input.milestone {
        issue.milestone = milestone(number)?;
    }
    if let Some(priority) = input.priority {
        issue.priority = choice("priority", priority)?;
    }
    if let Some(kind) = input.kind {
        issue.kind = choice("kind", kind)?;
    }
    if let Some(number) = input.parent {
        issue.parent = parent(number)?;
    }
    if let Some(minutes) = input.time_estimate {
        issue.time_estimate = time_estimate(minutes)?;
    }
    let marks = input.confidential.filter(|wanted| *wanted != issue.confidential);
    if let Some(confidential) = marks {
        check_may_mark(gate)?;
        if !confidential {
            check_confirmed(sent.as_deref(), read.as_deref())?;
        }
        issue.confidential = confidential;
    }
    if mode == Mode::DryRun {
        issue.labels = split(&labels_csv);
        issue.assignees = split(&assignees_csv);
        check_edit(ctx, gate, &issue, &stored, earlier).await?;
        earlier.keep(&issue);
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
        parent: input
            .parent
            .map(|parent| parent.map_or(ParentChange::Clear, ParentChange::Set)),
        time_estimate: input
            .time_estimate
            .map(|minutes| minutes.map_or(TimeEstimateChange::Clear, TimeEstimateChange::Set)),
        confidential: marks,
        expected_version: sent.or(read),
    };
    let send = || tracker_client::edit_issue(gate.link, &gate.target.resolved.uid, &gate.viewer, number, &req);
    let written = tracker_client::admitting_confidential(ctx, send)
        .await
        .map_err(|e| tracker_error(&e))?;
    if !written {
        return Err(edit_conflict());
    }
    gate.record(ctx, principal, "issue.edit", &format!("#{number}"), None)
        .await;
    if let Some(confidential) = marks {
        let action = if confidential {
            "issue.make_confidential"
        } else {
            "issue.make_public"
        };
        gate.record(ctx, principal, action, &format!("#{number}"), None).await;
    }
    current(gate, headers, number).await
}

fn split(csv: &str) -> Vec<String> {
    csv.split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect()
}

/// Issue `number` as stored now, as a read of it answers.
async fn current(gate: &Gate<'_>, headers: &HeaderMap, number: u64) -> Result<Response, ApiError> {
    let mut issue = gate.existing(number).await?;
    let version = issue.version.take();
    answer(StatusCode::OK, &gate.issue(headers, issue), version.as_deref())
}

/// Closes or reopens issue `number` through its own endpoint.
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
    let w = Writer {
        ctx,
        principal,
        gate: &gate,
        headers,
    };
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            w.gate.target.require_unarchived()?;
            change_status(w, mode, number, status, &mut Previewed::default()).await
        })
        .await;
    Ok(response)
}

/// Closes or reopens issue `number` as the token's owner, who the tracker
/// records as having closed it. `earlier` is as in [`edit_issue`].
pub(super) async fn change_status(
    w: Writer<'_>,
    mode: Mode,
    number: u64,
    status: IssueStatus,
    earlier: &mut Previewed,
) -> Result<Response, ApiError> {
    let Writer {
        ctx,
        principal,
        gate,
        headers,
    } = w;
    let actor = gate.actor(principal);
    if mode == Mode::DryRun {
        let issue = earlier.issue(gate, number, None).await?;
        let issue = preview_status(gate, issue, status, actor).await?;
        earlier.keep(&issue);
        return Ok(Json(gate.issue(headers, issue)).into_response());
    }
    let repo_uid = &gate.target.resolved.uid;
    let (written, action) = match status {
        IssueStatus::Closed => (
            tracker_client::close_issue(gate.link, repo_uid, &gate.viewer, number, actor).await,
            "issue.close",
        ),
        IssueStatus::Open => (
            tracker_client::reopen_issue(gate.link, repo_uid, &gate.viewer, number, actor).await,
            "issue.reopen",
        ),
    };
    if !written.map_err(|e| tracker_error(&e))? {
        return Err(edit_conflict());
    }
    gate.record(ctx, principal, action, &format!("#{number}"), None).await;
    current(gate, headers, number).await
}

/// `issue` as closing or reopening it would leave it.
///
/// Mirrors tracker's `close` and `reopen`: the issue moves to the workflow's
/// first state of that kind, and one already of that kind is refused.
async fn preview_status(
    gate: &Gate<'_>,
    mut issue: IssueSummary,
    status: IssueStatus,
    actor: &str,
) -> Result<IssueSummary, ApiError> {
    if issue.status == status {
        let message = gitquarry_i18n::shared::tracker::issue_wrong_status(Locale::En);
        return Err(ApiError::new(ErrorCode::InvalidParameter, message));
    }
    let (config, _etag) = gate
        .target
        .resolved
        .remote
        .get_repo_config()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let terminal = status == IssueStatus::Closed;
    let Some(state) = config
        .effective_workflow_states()
        .iter()
        .find(|s| s.terminal == terminal)
        .cloned()
    else {
        return Err(ApiError::internal(&anyhow::anyhow!(
            "the repo's workflow has no state with terminal={terminal}"
        )));
    };
    let now = gitquarry_wire::time::now_stamp();
    issue.version = None;
    issue.status = status;
    issue.state = state.id;
    (issue.closed_by, issue.closed_at, issue.close_reason) = if terminal {
        (Some(actor.to_string()), Some(now.clone()), Some(CloseReasonDto::Manual))
    } else {
        (None, None, None)
    };
    issue.updated_at = now;
    Ok(issue)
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
