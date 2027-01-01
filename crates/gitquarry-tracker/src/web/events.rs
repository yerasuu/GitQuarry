//! Issue event thread handler.

use super::dto::issue_event_dto;
use super::issue_time::reader_from;
use super::questions::scope;
use super::*;

pub(super) async fn handler_issue_events(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let ((target, viewer), reader) = match scope(&params).and_then(|scope| Ok((scope, reader_from(&params)?))) {
        Ok(parsed) => parsed,
        Err(resp) => return *resp,
    };
    match issue::events::list_read_by(&state, &target, &viewer, number, &reader).await {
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
