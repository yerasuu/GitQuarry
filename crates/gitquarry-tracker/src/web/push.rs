//! Core -> tracker push endpoint.

use super::*;

// ---- core -> tracker push ----

/// `POST /_internal/tracker/merge-request-merged` — core's own MR-merge code
/// path pushes here (`AppContext.tracker`, if configured) right after a
/// merge lands, carrying the merged MR's `title`/`description` directly so
/// this never needs a round trip back to ask for them.
pub(super) async fn handler_merge_request_merged(
    State(state): State<Arc<TrackerState>>,
    Json(notification): Json<MergeRequestMergedNotification>,
) -> Response {
    let target = match validate::validate_uid(notification.repo_uid.as_str()) {
        Ok(uid) => TrackerTarget { uid },
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let actor = match actor_from(&notification.actor) {
        Ok(actor) => actor,
        Err(resp) => return *resp,
    };
    match issue::close_referenced_by_merge_request(
        &state,
        &target,
        notification.mr_number,
        &notification.title,
        &notification.description,
        actor,
        API_LOCALE,
    )
    .await
    {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => error_response(e),
    }
}

/// `POST /_internal/tracker/merge-request-referenced` — a merge request that
/// was just stored mentions issues it didn't mention before.
pub(super) async fn handler_merge_request_referenced(
    State(state): State<Arc<TrackerState>>,
    Json(notification): Json<MergeRequestReferencedNotification>,
) -> Response {
    let target = match validate::validate_uid(notification.repo_uid.as_str()) {
        Ok(uid) => TrackerTarget { uid },
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let actor = match actor_from(&notification.actor) {
        Ok(actor) => actor,
        Err(resp) => return *resp,
    };
    issue::events::record_merge_request_references(
        &state,
        &target,
        notification.mr_number,
        &notification.issues,
        actor,
    )
    .await;
    StatusCode::OK.into_response()
}
