//! Issue event thread handler.

use super::dto::issue_event_dto;
use super::*;

pub(super) async fn handler_issue_events(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let viewer = match viewer_from(&params) {
        Ok(viewer) => viewer,
        Err(resp) => return *resp,
    };
    match issue::events::list(&state, &target, &viewer, number).await {
        Ok(Some(listed)) => Json(IssueEventsDto {
            events: listed
                .events
                .into_iter()
                .map(|(id, event)| issue_event_dto(id, event))
                .collect(),
            partial: listed.partial,
            unreadable: listed.unreadable,
        })
        .into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such issue"),
        Err(e) => error_response(e),
    }
}
