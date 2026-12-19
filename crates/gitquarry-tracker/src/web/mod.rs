//! This process's own loopback HTTP server — `listen` in
//! `gitquarry-tracker.toml`. Every route takes `?uid=` (tracker only ever
//! addresses a repo by its uid, never a display name) plus, for a write,
//! an `actor` field carrying the already-decided identity `webui` resolved
//! before ever reaching here — tracker itself has zero session/CSRF concept
//! of its own (`docs/tracker-binary-split-concept.md`'s auth-model decision).
//! Every response here is English-only, machine-to-machine, same posture
//! `gitquarry_core::internal_api`'s own `API_LOCALE` doc comment gives.

use crate::core_client::CoreUnavailable;
use crate::domain::{DomainError, board, issue, milestone};
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::board::{Board, BoardCard, BoardColumn, CardRef};
use crate::storage::issues::{IssueComment, IssueMeta, IssueStatus};
use crate::storage::milestones::{MilestoneMeta, MilestoneStatus};
use crate::validate;
use anyhow::{Context, Result};
use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use gitquarry_wire::ipc::AcceptedTokens;
use gitquarry_wire::shutdown::{Grace, ModuleShutdown};
use gitquarry_wire::tracker::*;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;

const API_LOCALE: gitquarry_i18n::Locale = gitquarry_i18n::Locale::En;

async fn handler_health() -> &'static str {
    "ok"
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    #[derive(Serialize)]
    struct ErrorBody {
        error: String,
    }
    (status, Json(ErrorBody { error: message.into() })).into_response()
}

/// Only a [`DomainError`] carries text written for the requester. Anything
/// else can quote an S3 key, a bucket endpoint or core's own URL, so it is
/// logged in full here and answered with a fixed sentence.
fn error_response(e: anyhow::Error) -> Response {
    match e.downcast_ref::<DomainError>() {
        Some(DomainError::Invalid(m)) => json_error(StatusCode::BAD_REQUEST, m.as_str()),
        Some(DomainError::NotFound(m)) => json_error(StatusCode::NOT_FOUND, m.as_str()),
        Some(DomainError::Forbidden(m)) => json_error(StatusCode::FORBIDDEN, m.as_str()),
        None if e.is::<CoreUnavailable>() => {
            tracing::error!(target: "gitquarry_tracker::web", error = %format!("{e:#}"), "call to gitquarry-core failed");
            json_error(StatusCode::BAD_GATEWAY, "gitquarry-core request failed")
        }
        None => {
            tracing::error!(target: "gitquarry_tracker::web", error = %format!("{e:#}"), "tracker request failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

fn target_from(params: &HashMap<String, String>) -> Result<TrackerTarget, Box<Response>> {
    let Some(raw) = params.get("uid") else {
        return Err(Box::new(json_error(StatusCode::BAD_REQUEST, "missing ?uid=")));
    };
    match validate::validate_uid(raw) {
        Ok(uid) => Ok(TrackerTarget { uid }),
        Err(e) => Err(Box::new(json_error(StatusCode::BAD_REQUEST, e.to_string()))),
    }
}

fn issue_summary(issue: IssueMeta, states: &[WorkflowState]) -> IssueSummary {
    IssueSummary {
        status: status_dto(issue.status(states)),
        state: issue.state_id().to_string(),
        number: issue.number,
        title: issue.title,
        body: issue.body,
        author: issue.author,
        assignees: issue.assignees,
        labels: issue.labels,
        milestone: issue.milestone,
        parent: issue.parent,
        blocks: issue.blocks,
        blocked_by: issue.blocked_by,
        estimate: issue.estimate,
        priority: issue.priority,
        kind: issue.kind,
        created_at: issue.created_at,
        updated_at: issue.updated_at,
        closed_by: issue.closed_by,
        closed_at: issue.closed_at,
    }
}

fn status_dto(status: IssueStatus) -> gitquarry_wire::tracker::IssueStatus {
    match status {
        IssueStatus::Open => gitquarry_wire::tracker::IssueStatus::Open,
        IssueStatus::Closed => gitquarry_wire::tracker::IssueStatus::Closed,
    }
}

fn issue_ref_dto(issue: issue::IssueRef) -> IssueRefDto {
    IssueRefDto {
        number: issue.number,
        title: issue.title,
        status: status_dto(issue.status),
    }
}

fn issue_refs_dto(refs: issue::IssueRefs) -> IssueRefsDto {
    IssueRefsDto {
        issues: refs.issues.into_iter().map(issue_ref_dto).collect(),
        partial: refs.partial,
    }
}

fn comment_dto(id: String, comment: IssueComment) -> IssueCommentDto {
    IssueCommentDto {
        id,
        author: comment.author,
        body: comment.body,
        created_at: comment.created_at,
    }
}

fn milestone_summary(m: MilestoneMeta) -> MilestoneSummaryDto {
    let overdue = milestone::is_overdue(&m, &milestone::today());
    MilestoneSummaryDto {
        number: m.number,
        title: m.title,
        description: m.description,
        due_date: m.due_date,
        start_date: m.start_date,
        overdue,
        status: match m.status {
            MilestoneStatus::Open => gitquarry_wire::tracker::MilestoneStatus::Open,
            MilestoneStatus::Closed => gitquarry_wire::tracker::MilestoneStatus::Closed,
        },
        open_issues: m.open_issues,
        closed_issues: m.closed_issues,
        created_at: m.created_at,
        updated_at: m.updated_at,
    }
}

fn card_ref_from(dto: CardRefDto) -> CardRef {
    match dto {
        CardRefDto::Issue(n) => CardRef::Issue(n),
        CardRefDto::MergeRequest(n) => CardRef::MergeRequest(n),
        CardRefDto::Note(t) => CardRef::Note(t),
    }
}

fn card_ref_dto(card: CardRef) -> CardRefDto {
    match card {
        CardRef::Issue(n) => CardRefDto::Issue(n),
        CardRef::MergeRequest(n) => CardRefDto::MergeRequest(n),
        CardRef::Note(t) => CardRefDto::Note(t),
    }
}

fn board_dto(board: Board) -> BoardStateDto {
    BoardStateDto {
        columns: board
            .columns
            .into_iter()
            .map(|c: BoardColumn| BoardColumnDto {
                name: c.name,
                bound_state: c.bound_state,
                wip_limit: c.wip_limit,
                cards: c
                    .cards
                    .into_iter()
                    .map(|card: BoardCard| BoardCardDto {
                        id: card.id,
                        card: card_ref_dto(card.card),
                    })
                    .collect(),
            })
            .collect(),
        next_card_id: board.next_card_id,
    }
}

// ---- issues ----

/// `?numbers=1,2,3` reads only those issues, each with one get, instead of
/// every issue of the repo: what a board needs for its cards.
async fn handler_issue_list(
    State(state): State<Arc<TrackerState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let status_filter = params.get("status").and_then(|s| match s.as_str() {
        "open" => Some(IssueStatus::Open),
        "closed" => Some(IssueStatus::Closed),
        _ => None,
    });
    let numbers = match params.get("numbers").map(|raw| validate::validate_issue_numbers(raw)) {
        Some(Ok(numbers)) => Some(numbers),
        Some(Err(e)) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
        None => None,
    };
    let states = match issue::workflow_states(&state, &target).await {
        Ok(states) => states,
        Err(e) => return error_response(e),
    };
    let listed = match numbers {
        Some(numbers) => issue::get_many(&state, &target, &numbers).await.map(|mut issues| {
            if let Some(status) = status_filter {
                issues.retain(|issue| issue.status(&states) == status);
            }
            issues
        }),
        None => issue::list(&state, &target, status_filter).await,
    };
    match listed {
        Ok(issues) => Json(
            issues
                .into_iter()
                .map(|issue| issue_summary(issue, &states))
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_issue_state_ids(
    State(state): State<Arc<TrackerState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match issue::state_ids_in_use(&state, &target).await {
        Ok(ids) => Json(ids).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_issue_field_ids(
    State(state): State<Arc<TrackerState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match issue::field_ids_in_use(&state, &target).await {
        Ok(ids) => Json(ids).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_issue_get(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let states = match issue::workflow_states(&state, &target).await {
        Ok(states) => states,
        Err(e) => return error_response(e),
    };
    match issue::get(&state, &target, number).await {
        Ok(Some(issue)) => Json(issue_summary(issue, &states)).into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such issue"),
        Err(e) => error_response(e),
    }
}

async fn handler_issue_create(
    State(state): State<Arc<TrackerState>>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<CreateIssueRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let states = match issue::workflow_states(&state, &target).await {
        Ok(states) => states,
        Err(e) => return error_response(e),
    };
    let fields = issue::IssueFields {
        priority: req.priority.as_deref(),
        kind: req.kind.as_deref(),
    };
    match issue::create_with_fields(&state, &target, &req.title, &req.body, &req.actor, fields, API_LOCALE).await {
        Ok(issue) => Json(issue_summary(issue, &states)).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_issue_edit(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<EditIssueRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let edit = issue::IssueEdit {
        title: &req.title,
        body: &req.body,
        labels_csv: &req.labels_csv,
        assignees_csv: &req.assignees_csv,
        milestone: req.milestone,
        fields: issue::IssueFields {
            priority: req.priority.as_deref(),
            kind: req.kind.as_deref(),
        },
    };
    match issue::edit(&state, &target, number, edit, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_issue_change(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<IssueChangeRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let change = match &req {
        IssueChangeRequest::AddLabel(name) => issue::IssueChange::AddLabel(name),
        IssueChangeRequest::RemoveLabel(name) => issue::IssueChange::RemoveLabel(name),
        IssueChangeRequest::SetAssignee(username) => issue::IssueChange::SetAssignee(username.as_deref()),
        IssueChangeRequest::SetMilestone(number) => issue::IssueChange::SetMilestone(*number),
        IssueChangeRequest::SetLabels(names) => issue::IssueChange::SetLabels(names),
        IssueChangeRequest::SetAssignees(usernames) => issue::IssueChange::SetAssignees(usernames),
        IssueChangeRequest::SetPriority(id) => issue::IssueChange::SetPriority(id.as_deref()),
        IssueChangeRequest::SetKind(id) => issue::IssueChange::SetKind(id.as_deref()),
        IssueChangeRequest::SetEstimate(points) => issue::IssueChange::SetEstimate(*points),
    };
    match issue::change(&state, &target, number, change, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_issue_relations(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match issue::relations(&state, &target, number).await {
        Ok(Some(relations)) => Json(IssueRelationsDto {
            ancestors: relations.ancestors.into_iter().map(issue_ref_dto).collect(),
            children: issue_refs_dto(relations.children),
            blocked_by: relations.blocked_by.into_iter().map(issue_ref_dto).collect(),
            blocks: relations.blocks.into_iter().map(issue_ref_dto).collect(),
            mentioned_in: issue_refs_dto(relations.mentioned_in),
        })
        .into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such issue"),
        Err(e) => error_response(e),
    }
}

async fn handler_merge_request_mentions(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match issue::merge_request_mentions(&state, &target, number).await {
        Ok(refs) => Json(issue_refs_dto(refs)).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_issue_edit_relations(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<EditIssueRelationsRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let edit = issue::RelationsEdit {
        parent: req.parent,
        blocks: &req.blocks,
        blocked_by: &req.blocked_by,
        estimate: req.estimate,
    };
    match issue::edit_relations(&state, &target, number, edit, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_issue_close(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<CloseIssueRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match issue::close(&state, &target, number, &req.actor, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_issue_reopen(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match issue::reopen(&state, &target, number, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_issue_transition(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<TransitionIssueRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match issue::transition(&state, &target, number, &req.state, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_issue_comments_list(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match issue::list_comments(&state, &target, number).await {
        Ok(comments) => Json(
            comments
                .into_iter()
                .map(|(id, c)| comment_dto(id, c))
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_issue_comment_add(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<AddIssueCommentRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match issue::add_comment(&state, &target, number, &req.actor, &req.body, API_LOCALE).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_issue_comment_edit(
    State(state): State<Arc<TrackerState>>,
    Path((number, comment_id)): Path<(u64, String)>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<EditIssueCommentRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match issue::edit_comment(&state, &target, number, &comment_id, &req.actor, &req.body, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_issue_comment_delete(
    State(state): State<Arc<TrackerState>>,
    Path((number, comment_id)): Path<(u64, String)>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<DeleteIssueCommentRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match issue::delete_comment(
        &state,
        &target,
        number,
        &comment_id,
        &req.actor,
        req.is_moderator,
        API_LOCALE,
    )
    .await
    {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => error_response(e),
    }
}

// ---- board ----

async fn handler_board_get(
    State(state): State<Arc<TrackerState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match board::get(&state, &target).await {
        Ok((board, _etag)) => Json(board_dto(board)).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_board_add_column(
    State(state): State<Arc<TrackerState>>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<AddBoardColumnRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match board::add_column(&state, &target, &req.name).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_board_rename_column(
    State(state): State<Arc<TrackerState>>,
    Path(column_index): Path<usize>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<RenameBoardColumnRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match board::rename_column(&state, &target, column_index, &req.name, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_board_reorder_column(
    State(state): State<Arc<TrackerState>>,
    Path(column_index): Path<usize>,
    Query(params): Query<HashMap<String, String>>,
    Json(direction): Json<ReorderDirection>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let result = match direction {
        ReorderDirection::Up => board::move_column_up(&state, &target, column_index, API_LOCALE).await,
        ReorderDirection::Down => board::move_column_down(&state, &target, column_index, API_LOCALE).await,
    };
    match result {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_board_column_settings(
    State(state): State<Arc<TrackerState>>,
    Path(column_index): Path<usize>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<BoardColumnSettingsRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match board::set_column_settings(
        &state,
        &target,
        column_index,
        req.bound_state.as_deref(),
        req.wip_limit,
        API_LOCALE,
    )
    .await
    {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_board_remove_column(
    State(state): State<Arc<TrackerState>>,
    Path(column_index): Path<usize>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match board::remove_column(&state, &target, column_index, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_board_add_card(
    State(state): State<Arc<TrackerState>>,
    Path(column_index): Path<usize>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<AddBoardCardRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match board::add_card(&state, &target, column_index, card_ref_from(req.card), API_LOCALE).await {
        Ok(added) => Json(MoveBoardCardResponse {
            ok: added.cas == s3db::Cas::Ok,
            transitioned: added.transition.map(|t| TransitionedIssueDto {
                number: t.number,
                state: t.state,
            }),
        })
        .into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_board_move_card(
    State(state): State<Arc<TrackerState>>,
    Path(card_id): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<MoveBoardCardRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match board::move_card_to_position(
        &state,
        &target,
        card_id,
        req.to_column_index,
        req.to_position,
        API_LOCALE,
    )
    .await
    {
        Ok(moved) => Json(MoveBoardCardResponse {
            ok: moved.cas == s3db::Cas::Ok,
            transitioned: moved.transition.map(|t| TransitionedIssueDto {
                number: t.number,
                state: t.state,
            }),
        })
        .into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_board_reorder_card(
    State(state): State<Arc<TrackerState>>,
    Path(card_id): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(direction): Json<ReorderDirection>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let result = match direction {
        ReorderDirection::Up => board::move_card_up(&state, &target, card_id, API_LOCALE).await,
        ReorderDirection::Down => board::move_card_down(&state, &target, card_id, API_LOCALE).await,
    };
    match result {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_board_remove_card(
    State(state): State<Arc<TrackerState>>,
    Path(card_id): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match board::remove_card(&state, &target, card_id, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

// ---- milestones ----

async fn handler_milestone_list(
    State(state): State<Arc<TrackerState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let listed = if params.contains_key("reconcile") {
        milestone::list_reconciled(&state, &target).await
    } else {
        milestone::list(&state, &target).await
    };
    match listed {
        Ok(milestones) => Json(milestones.into_iter().map(milestone_summary).collect::<Vec<_>>()).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_milestone_get(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match milestone::get(&state, &target, number).await {
        Ok(Some(m)) => Json(milestone_summary(m)).into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such milestone"),
        Err(e) => error_response(e),
    }
}

async fn handler_milestone_create(
    State(state): State<Arc<TrackerState>>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<CreateMilestoneRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match milestone::create(
        &state,
        &target,
        &req.title,
        &req.description,
        &req.due_date,
        &req.start_date,
    )
    .await
    {
        Ok(m) => Json(milestone_summary(m)).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_milestone_edit(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<EditMilestoneRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match milestone::edit(
        &state,
        &target,
        number,
        milestone::MilestoneEdit {
            title: &req.title,
            description: &req.description,
            due_date: &req.due_date,
            start_date: &req.start_date,
        },
        API_LOCALE,
    )
    .await
    {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_milestone_close(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match milestone::close(&state, &target, number, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

async fn handler_milestone_reopen(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match milestone::reopen(&state, &target, number, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

// ---- core -> tracker push ----

/// `POST /_internal/tracker/merge-request-merged` — core's own MR-merge code
/// path pushes here (`AppContext.tracker`, if configured) right after a
/// merge lands, carrying the merged MR's `title`/`description` directly so
/// this never needs a round trip back to ask for them.
async fn handler_merge_request_merged(
    State(state): State<Arc<TrackerState>>,
    Json(notification): Json<MergeRequestMergedNotification>,
) -> Response {
    let target = match validate::validate_uid(notification.repo_uid.as_str()) {
        Ok(uid) => TrackerTarget { uid },
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    match issue::close_referenced_by_merge_request(
        &state,
        &target,
        notification.mr_number,
        &notification.title,
        &notification.description,
        API_LOCALE,
    )
    .await
    {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => error_response(e),
    }
}

pub fn router(state: Arc<TrackerState>) -> Router {
    Router::new()
        .route("/_internal/health", get(handler_health))
        .route("/_internal/issues", get(handler_issue_list).post(handler_issue_create))
        .route("/_internal/issues/state-ids", get(handler_issue_state_ids))
        .route("/_internal/issues/field-ids", get(handler_issue_field_ids))
        .route("/_internal/issues/{number}", get(handler_issue_get))
        .route("/_internal/issues/{number}/edit", post(handler_issue_edit))
        .route("/_internal/issues/{number}/change", post(handler_issue_change))
        .route(
            "/_internal/issues/{number}/relations",
            get(handler_issue_relations).post(handler_issue_edit_relations),
        )
        .route("/_internal/issues/{number}/close", post(handler_issue_close))
        .route("/_internal/issues/{number}/reopen", post(handler_issue_reopen))
        .route("/_internal/issues/{number}/transition", post(handler_issue_transition))
        .route(
            "/_internal/issues/{number}/comments",
            get(handler_issue_comments_list).post(handler_issue_comment_add),
        )
        .route(
            "/_internal/issues/{number}/comments/{comment_id}/edit",
            post(handler_issue_comment_edit),
        )
        .route(
            "/_internal/issues/{number}/comments/{comment_id}/delete",
            post(handler_issue_comment_delete),
        )
        .route(
            "/_internal/merge-requests/{number}/mentions",
            get(handler_merge_request_mentions),
        )
        .route("/_internal/board", get(handler_board_get))
        .route("/_internal/board/columns", post(handler_board_add_column))
        .route(
            "/_internal/board/columns/{column_index}/rename",
            post(handler_board_rename_column),
        )
        .route(
            "/_internal/board/columns/{column_index}/reorder",
            post(handler_board_reorder_column),
        )
        .route(
            "/_internal/board/columns/{column_index}/settings",
            post(handler_board_column_settings),
        )
        .route(
            "/_internal/board/columns/{column_index}/remove",
            post(handler_board_remove_column),
        )
        .route(
            "/_internal/board/columns/{column_index}/cards",
            post(handler_board_add_card),
        )
        .route("/_internal/board/cards/{card_id}/move", post(handler_board_move_card))
        .route(
            "/_internal/board/cards/{card_id}/reorder",
            post(handler_board_reorder_card),
        )
        .route(
            "/_internal/board/cards/{card_id}/remove",
            post(handler_board_remove_card),
        )
        .route(
            "/_internal/milestones",
            get(handler_milestone_list).post(handler_milestone_create),
        )
        .route("/_internal/milestones/{number}", get(handler_milestone_get))
        .route("/_internal/milestones/{number}/edit", post(handler_milestone_edit))
        .route("/_internal/milestones/{number}/close", post(handler_milestone_close))
        .route("/_internal/milestones/{number}/reopen", post(handler_milestone_reopen))
        .route(
            "/_internal/tracker/merge-request-merged",
            post(handler_merge_request_merged),
        )
        .with_state(state)
}

/// Serves [`router`] on `bind` behind the internal-token check until
/// `shutdown` starts draining, then lets open connections finish for up to
/// `grace` ([`ModuleShutdown::serve`]).
///
/// # Errors
///
/// When `bind` can't be bound, or the server stops with an I/O error.
pub async fn run_server(
    bind: &str,
    state: Arc<TrackerState>,
    accepted: AcceptedTokens,
    shutdown: &ModuleShutdown,
    grace: Grace,
) -> Result<()> {
    let accepted = Arc::new(accepted);
    let app = router(state).layer(axum::middleware::from_fn(move |req, next| {
        let accepted = Arc::clone(&accepted);
        async move { gitquarry_wire::ipc::require_internal_token(&accepted, req, next).await }
    }));
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding gitquarry-tracker's own listener to {bind}"))?;
    shutdown.serve(listener, app, grace, "gitquarry-tracker").await
}
