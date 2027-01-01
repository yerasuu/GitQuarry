//! The one place that keeps an archived repo from changing. It is here and not
//! only in core's callers because every write to a tracker ends here, whichever
//! page or API route sent it.

use super::{API_LOCALE, error_response, json_error, target_from};
use crate::state::TrackerState;
use axum::Json;
use axum::extract::{Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use gitquarry_wire::tracker::{RepoState, TrackerErrorBody, TrackerErrorCode};
use std::collections::HashMap;
use std::sync::Arc;

/// Refuses whatever isn't a read while core says that the repo it names is
/// archived. Nothing is written either when core doesn't answer or the repo is gone.
pub(super) async fn refuse_writes(State(state): State<Arc<TrackerState>>, req: Request, next: Next) -> Response {
    if req.method().is_safe() {
        return next.run(req).await;
    }
    let Ok(Query(params)) = Query::<HashMap<String, String>>::try_from_uri(req.uri()) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid query string");
    };
    let target = match target_from(&params) {
        Ok(target) => target,
        Err(refused) => return *refused,
    };
    match state.core.repo_state(target.uid.as_str()).await {
        Ok(Some(RepoState { archived: false })) => next.run(req).await,
        Ok(Some(RepoState { archived: true })) => {
            let body = TrackerErrorBody {
                error: gitquarry_i18n::shared::repo::repo_is_archived(API_LOCALE),
                code: Some(TrackerErrorCode::Archived),
            };
            (StatusCode::FORBIDDEN, Json(body)).into_response()
        }
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such repo"),
        Err(e) => error_response(e),
    }
}
