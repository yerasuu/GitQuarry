//! This process's own loopback HTTP server — `listen` in
//! `gitquarry-tracker.toml`. Every route takes `?uid=` (tracker only ever
//! addresses a repo by its uid, never a display name) plus, for a write,
//! an `actor` field carrying the already-decided identity `webui` resolved
//! before ever reaching here — tracker itself has zero session/CSRF concept
//! of its own (`docs/tracker-binary-split-concept.md`'s auth-model decision).
//! `?viewer=` says in the same way whom an answer is for ([`viewer_from`]).
//! Every response here is English-only, machine-to-machine, same posture
//! `gitquarry_core::internal_api`'s own `API_LOCALE` doc comment gives.

mod archived;
mod board;
mod comments;
mod dto;
mod events;
mod issue_time;
mod issue_view;
mod issues;
mod kept_time;
mod listing;
mod milestones;
mod push;
mod questions;
mod subscription;

use crate::core_client::CoreUnavailable;
use crate::domain::{DomainError, issue, milestone};
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::IssueStatus;
use crate::validate;
use anyhow::{Context, Result};
use axum::routing::{get, post};
use axum::{Extension, Router};
use gitquarry_wire::ipc::{AcceptedTokens, require_internal_token};
use gitquarry_wire::shutdown::{Grace, ModuleShutdown};
use gitquarry_wire::{Uid, without_contents};
use std::sync::Arc;

// Shared so the handler submodules (`use super::*`) reach them unchanged.
pub(crate) use axum::Json;
pub(crate) use axum::extract::{Path, Query, State};
pub(crate) use axum::http::StatusCode;
pub(crate) use axum::response::{IntoResponse, Response};
pub(crate) use gitquarry_wire::tracker::*;
pub(crate) use std::collections::HashMap;

const API_LOCALE: gitquarry_i18n::Locale = gitquarry_i18n::Locale::En;

async fn handler_health() -> &'static str {
    "ok"
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    let body = TrackerErrorBody {
        error: message.into(),
        code: None,
    };
    (status, Json(body)).into_response()
}

/// Only a [`DomainError`] carries text written for the requester. Anything
/// else can quote an S3 key, a bucket endpoint or core's own URL, so it is
/// logged in full here and answered with a fixed sentence.
fn error_response(e: anyhow::Error) -> Response {
    match e.downcast_ref::<DomainError>() {
        Some(DomainError::Invalid(m)) => json_error(StatusCode::BAD_REQUEST, m.as_str()),
        Some(DomainError::NotFound(m)) => json_error(StatusCode::NOT_FOUND, m.as_str()),
        Some(DomainError::Forbidden(m)) => json_error(StatusCode::FORBIDDEN, m.as_str()),
        Some(DomainError::Conflict(m)) => {
            let body = TrackerErrorBody {
                error: m.clone(),
                code: Some(TrackerErrorCode::EditConflict),
            };
            (StatusCode::CONFLICT, Json(body)).into_response()
        }
        Some(DomainError::LimitReached(m)) => {
            let body = TrackerErrorBody {
                error: m.clone(),
                code: Some(TrackerErrorCode::LimitReached),
            };
            (StatusCode::CONFLICT, Json(body)).into_response()
        }
        Some(DomainError::ReaderFloor(m)) => {
            let body = TrackerErrorBody {
                error: m.clone(),
                code: Some(TrackerErrorCode::ReaderFloor),
            };
            (StatusCode::CONFLICT, Json(body)).into_response()
        }
        None if e.is::<CoreUnavailable>() => {
            tracing::error!(target: "gitquarry_tracker::web", error = %without_contents(&e), "call to gitquarry-core failed");
            json_error(StatusCode::BAD_GATEWAY, "gitquarry-core request failed")
        }
        None => {
            tracing::error!(target: "gitquarry_tracker::web", error = %without_contents(&e), "tracker request failed");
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

/// Whom the answer is for, as core decided it. A request that doesn't say gets
/// what is public. One that can't be read is refused rather than answered as
/// public: core means more by it than this process understands.
///
/// Whatever answers with issues or changes one takes the viewer, so a handler
/// that skips this doesn't compile.
fn viewer_from(params: &HashMap<String, String>) -> Result<Viewer, Box<Response>> {
    params.get(VIEWER_PARAM).map_or_else(
        || Ok(Viewer::public()),
        |raw| validate::validate_viewer(raw).map_err(|e| Box::new(json_error(StatusCode::BAD_REQUEST, e.to_string()))),
    )
}

/// Every write names the user core resolved from its session; tracker
/// records it as given, so its shape is checked here before anything runs.
fn actor_from(raw: &str) -> Result<&str, Box<Response>> {
    validate::validate_actor(raw).map_err(|e| Box::new(json_error(StatusCode::BAD_REQUEST, e.to_string())))
}

/// The account behind [`actor_from`], which is stored with what they write.
fn actor_uid_from(raw: Option<Uid>) -> Result<Option<Uid>, Box<Response>> {
    raw.map(|uid| validate::validate_uid(uid.as_str()))
        .transpose()
        .map_err(|e| Box::new(json_error(StatusCode::BAD_REQUEST, e.to_string())))
}

pub fn router(state: Arc<TrackerState>) -> Router {
    let listings = Arc::new(listing::IssueListings::default());
    Router::new()
        .route("/_internal/health", get(handler_health))
        .route(
            "/_internal/issues",
            get(issues::handler_issue_list).post(issues::handler_issue_create),
        )
        .route("/_internal/issues/view", get(issue_view::handler_issue_view))
        .route("/_internal/issues/state-ids", get(issues::handler_issue_state_ids))
        .route("/_internal/issues/field-ids", get(issues::handler_issue_field_ids))
        .route("/_internal/issues/{number}", get(issues::handler_issue_get))
        .route("/_internal/issues/{number}/edit", post(issues::handler_issue_edit))
        .route("/_internal/issues/{number}/change", post(issues::handler_issue_change))
        .route(
            "/_internal/issues/{number}/relations",
            get(issues::handler_issue_relations).post(issues::handler_issue_edit_relations),
        )
        .route(
            "/_internal/issues/{number}/related",
            get(issues::handler_issue_related).post(issues::handler_issue_edit_related),
        )
        .route(
            "/_internal/issues/{number}/merge-requests",
            get(issues::handler_issue_merge_requests),
        )
        .route("/_internal/issues/{number}/close", post(issues::handler_issue_close))
        .route("/_internal/issues/{number}/reopen", post(issues::handler_issue_reopen))
        .route(
            "/_internal/issues/{number}/transition",
            post(issues::handler_issue_transition),
        )
        .route("/_internal/issues/{number}/flag", post(issues::handler_issue_flag))
        .route("/_internal/issues/{number}/events", get(events::handler_issue_events))
        .route(
            "/_internal/issues/{number}/comments",
            get(comments::handler_issue_comments_list).post(comments::handler_issue_comment_add),
        )
        .route(
            "/_internal/issues/{number}/comments/{comment_id}/edit",
            post(comments::handler_issue_comment_edit),
        )
        .route(
            "/_internal/issues/{number}/comments/{comment_id}/delete",
            post(comments::handler_issue_comment_delete),
        )
        .route(
            "/_internal/issues/{number}/questions",
            get(questions::handler_issue_questions).post(questions::handler_question_ask),
        )
        .route(
            "/_internal/issues/{number}/questions/{id}/answer",
            post(questions::handler_question_answer),
        )
        .route(
            "/_internal/issues/{number}/questions/{id}/withdraw",
            post(questions::handler_question_withdraw),
        )
        .route(
            "/_internal/issues/{number}/questions/{id}/reassign",
            post(questions::handler_question_reassign),
        )
        .route(
            "/_internal/issues/{number}/time",
            get(issue_time::handler_issue_time).post(issue_time::handler_time_log),
        )
        .route(
            "/_internal/issues/{number}/time/{id}/edit",
            post(issue_time::handler_time_edit),
        )
        .route(
            "/_internal/issues/{number}/time/{id}/delete",
            post(issue_time::handler_time_delete),
        )
        .route(
            "/_internal/issues/{number}/subscription",
            get(subscription::handler_subscription_get).post(subscription::handler_subscription_set),
        )
        .route("/_internal/questions", get(questions::handler_repo_questions))
        .route(
            "/_internal/merge-requests/{number}/mentions",
            get(issues::handler_merge_request_mentions),
        )
        .route(
            "/_internal/merge-requests/{number}/issues",
            get(issues::handler_merge_request_issues).post(issues::handler_merge_request_edit_issues),
        )
        .route("/_internal/board", get(board::handler_board_get))
        .route("/_internal/board/columns", post(board::handler_board_add_column))
        .route(
            "/_internal/board/columns/replace",
            post(board::handler_board_replace_columns),
        )
        .route(
            "/_internal/board/columns/{column_index}/rename",
            post(board::handler_board_rename_column),
        )
        .route(
            "/_internal/board/columns/{column_index}/reorder",
            post(board::handler_board_reorder_column),
        )
        .route(
            "/_internal/board/columns/{column_index}/settings",
            post(board::handler_board_column_settings),
        )
        .route(
            "/_internal/board/columns/{column_index}/remove",
            post(board::handler_board_remove_column),
        )
        .route(
            "/_internal/board/columns/{column_index}/cards",
            post(board::handler_board_add_card),
        )
        .route(
            "/_internal/board/cards/{card_id}/move",
            post(board::handler_board_move_card),
        )
        .route(
            "/_internal/board/cards/{card_id}/reorder",
            post(board::handler_board_reorder_card),
        )
        .route(
            "/_internal/board/cards/{card_id}/remove",
            post(board::handler_board_remove_card),
        )
        .route(
            "/_internal/milestones",
            get(milestones::handler_milestone_list).post(milestones::handler_milestone_create),
        )
        .route("/_internal/milestones/{number}", get(milestones::handler_milestone_get))
        .route(
            "/_internal/milestones/{number}/edit",
            post(milestones::handler_milestone_edit),
        )
        .route(
            "/_internal/milestones/{number}/close",
            post(milestones::handler_milestone_close),
        )
        .route(
            "/_internal/milestones/{number}/reopen",
            post(milestones::handler_milestone_reopen),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state),
            archived::refuse_writes,
        ))
        // Out of that layer's reach: they record what came of a change that landed
        // in core while the repo still took it, and nobody would send them again.
        .route(
            "/_internal/tracker/merge-request-merged",
            post(push::handler_merge_request_merged),
        )
        .route(
            "/_internal/tracker/merge-request-referenced",
            post(push::handler_merge_request_referenced),
        )
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&listings),
            listing::forget_on_write,
        ))
        .layer(Extension(listings))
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
        async move { require_internal_token(&accepted, req, next).await }
    }));
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding gitquarry-tracker's own listener to {bind}"))?;
    shutdown.serve(listener, app, grace, "gitquarry-tracker").await
}
