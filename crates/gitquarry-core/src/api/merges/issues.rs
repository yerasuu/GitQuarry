//! `/_api/v1/repos/{uid}/merges/{number}/issues`: the issues a merge request
//! is linked to and those its text closes. The tracker holds them, and core
//! decides who may edit the links and whether the target branch closes any,
//! so a request needs its `merge_requests` permission and its `issues` one both.

use super::write::{existing, manageable, record};
use super::{Access, Gate, MrNumber, Status, domain_error};
use crate::api::auth::ApiPrincipal;
use crate::api::error::ApiError;
use crate::api::repos::{RepoUid, Target};
use crate::api::resource::Operation;
use crate::api::tracker::{self, tracker_error};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::domain::merge_request as mrs;
use crate::storage::merge_requests::{MergeRequestMeta, MrStatus};
use crate::tracker_client;
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use gitquarry_i18n::Locale;
use gitquarry_wire::tracker::{
    EditMergeRequestIssuesRequest, IssueMergeRequestDto, IssueStatus, LinkIssueDto, MergeRequestIssueDto,
    MergeRequestIssuesDto,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Serialize)]
struct LinkedIssue {
    number: u64,
    title: String,
    status: tracker::Status,
    kind: Option<String>,
    linked: bool,
    by_keyword: bool,
    closes: bool,
    blocked: Option<bool>,
    open_children: Option<usize>,
    confidential: bool,
}

impl From<MergeRequestIssueDto> for LinkedIssue {
    fn from(entry: MergeRequestIssueDto) -> Self {
        let around = entry.issue.child.and_then(|child| child.around);
        LinkedIssue {
            number: entry.issue.number,
            title: entry.issue.title,
            status: entry.issue.status.into(),
            kind: entry.issue.kind,
            linked: entry.linked,
            by_keyword: entry.by_keyword,
            closes: entry.closes,
            blocked: around.as_ref().map(|around| around.blocked),
            open_children: around.map(|around| around.total.saturating_sub(around.closed)),
            confidential: entry.issue.confidential,
        }
    }
}

/// Lowest number first and never paged, since the tracker caps them.
#[derive(Debug, Serialize)]
pub(in crate::api) struct LinkedIssues {
    items: Vec<LinkedIssue>,
    target_branch_closes: bool,
    will_close: Vec<u64>,
    partial: bool,
    unreadable: usize,
}

async fn answer(
    gate: &Gate,
    mr: &MergeRequestMeta,
    issues: MergeRequestIssuesDto,
) -> Result<Json<LinkedIssues>, ApiError> {
    let target_branch_closes = mrs::ClosingBranches::of(&gate.target.resolved)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .contains(&mr.target_branch);
    let will_close = if target_branch_closes && mr.status == MrStatus::Open {
        issues
            .issues
            .iter()
            .filter(|entry| entry.closes && entry.issue.status == IssueStatus::Open)
            .map(|entry| entry.issue.number)
            .collect()
    } else {
        Vec::new()
    };
    Ok(Json(LinkedIssues {
        items: issues.issues.into_iter().map(LinkedIssue::from).collect(),
        target_branch_closes,
        will_close,
        partial: issues.partial,
        unreadable: issues.unreadable,
    }))
}

/// `GET /_api/v1/repos/{uid}/merges/{number}/issues`.
pub(in crate::api) async fn issues(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: MrNumber,
) -> Result<Json<LinkedIssues>, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Access::Read).await?;
    let link = tracker::link_for(&ctx, &principal, &gate.target.resolved.uid, Operation::Read).await?;
    let viewer = tracker::token_viewer(&ctx, &principal, &gate.target.resolved.uid, Operation::Read).await?;
    let mr = existing(&ctx, &gate, number.get()?).await?;
    let issues = tracker_client::merge_request_issues(link, &gate.target.resolved.uid, &viewer, mr.number)
        .await
        .map_err(|e| tracker_error(&e))?
        .ok_or_else(super::no_such_mr)?;
    answer(&gate, &mr, issues).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkInput {
    number: u64,
    closes: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IssuesInput {
    #[serde(default)]
    add: Vec<LinkInput>,
    #[serde(default)]
    remove: Vec<u64>,
}

/// `POST /_api/v1/repos/{uid}/merges/{number}/issues`: links the merge request
/// to the issues in `add` and takes its links to those in `remove` away.
/// Answers its issues afterwards; a dry run asks the tracker for the same.
pub(in crate::api) async fn edit_issues(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: MrNumber,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Access::Write).await?;
    let link = tracker::link_for(&ctx, &principal, &gate.target.resolved.uid, Operation::Write).await?;
    let viewer = tracker::token_viewer(&ctx, &principal, &gate.target.resolved.uid, Operation::Write).await?;
    let number = number.get()?;
    let (ctx, principal, gate, viewer) = (&*ctx, &principal, &gate, &viewer);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: IssuesInput = parse(&body)?;
            gate.target.require_unarchived()?;
            let mr = manageable(ctx, principal, gate, number).await?;
            mrs::require_links_editable(&mr, Locale::DEFAULT).map_err(|e| domain_error(&e))?;
            let request = EditMergeRequestIssuesRequest {
                actor: principal.user().username.clone(),
                add: input
                    .add
                    .into_iter()
                    .map(|LinkInput { number, closes }| LinkIssueDto { number, closes })
                    .collect(),
                remove: input.remove,
                dry_run: mode == Mode::DryRun,
            };
            let issues =
                tracker_client::edit_merge_request_issues(link, &gate.target.resolved.uid, viewer, number, &request)
                    .await
                    .map_err(|e| tracker_error(&e))?;
            if mode == Mode::Apply {
                record(ctx, principal, "merge_request.issues", gate, number, None).await;
            }
            Ok(answer(gate, &mr, issues).await?.into_response())
        })
        .await;
    Ok(response)
}

/// A merge request linked to an issue, as the issue's side lists it.
#[derive(Debug, Serialize)]
pub(in crate::api) struct LinkedMerge {
    number: u64,
    title: String,
    status: Status,
    closes: bool,
}

/// `links` with what each merge request says of itself, and how many of them
/// can't be read or are gone. The caller has checked [`super::may_read`].
///
/// # Errors
///
/// `internal` when the bucket can't be reached.
pub(in crate::api) async fn linked(
    ctx: &AppContext,
    target: &Target,
    links: Vec<IssueMergeRequestDto>,
) -> Result<(Vec<LinkedMerge>, usize), ApiError> {
    let found = mrs::linked(ctx, &target.resolved, &links)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    let items = found
        .items
        .into_iter()
        .map(|(mr, closes)| LinkedMerge {
            number: mr.number,
            title: mr.title,
            status: mr.status.into(),
            closes,
        })
        .collect();
    Ok((items, found.unreadable))
}
