//! Handlers for the time logged on issues.

use super::listing::IssueListings;
use super::questions::{bad_request, person_dto, question_actor, scope};
use super::*;
use crate::domain::issue::time::{self, LoggedTime, NewTime, TimeEdit, TimeRef};

fn entry_dto(issue: u64, logged: LoggedTime) -> TimeEntryDto {
    let LoggedTime { id, entry, damaged } = logged;
    TimeEntryDto {
        id,
        issue,
        person: person_dto(entry.person),
        minutes: entry.minutes,
        day: entry.day,
        note: entry.note,
        created_at: entry.created_at,
        edited_at: entry.edited_at,
        damaged,
    }
}

fn written(issue: u64, result: Result<LoggedTime>) -> Response {
    match result {
        Ok(logged) => Json(entry_dto(issue, logged)).into_response(),
        Err(e) => error_response(e),
    }
}

/// A reader that can't be read is refused: ignoring it would answer less than was
/// asked for as if there were no more.
pub(super) fn reader_from(params: &HashMap<String, String>) -> Result<TimeQuery, Box<Response>> {
    let Some(raw) = params.get(TIME_PARAM) else {
        return Ok(TimeQuery::default());
    };
    let Ok(reader) = serde_json::from_str::<TimeQuery>(raw) else {
        return Err(Box::new(json_error(StatusCode::BAD_REQUEST, "invalid time query")));
    };
    if let Some(uid) = &reader.uid {
        validate::validate_uid(uid.as_str()).map_err(|e| bad_request(&e))?;
    }
    Ok(reader)
}

pub(super) async fn handler_issue_time(
    State(state): State<Arc<TrackerState>>,
    Extension(listings): Extension<Arc<IssueListings>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let ((target, viewer), reader) = match scope(&params).and_then(|scope| Ok((scope, reader_from(&params)?))) {
        Ok(parsed) => parsed,
        Err(resp) => return *resp,
    };
    let entries = listings.time.of_issue(&state, &target, number);
    match time::list(&state, &target, &viewer, number, &reader, entries).await {
        Ok(Some(found)) => Json(IssueTimeDto {
            spent: found.spent,
            estimate: found.estimate,
            entries: found
                .entries
                .into_iter()
                .map(|logged| entry_dto(number, logged))
                .collect(),
            unreadable: found.unreadable,
            unreadable_ids: found.unreadable_ids,
        })
        .into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such issue"),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_time_log(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<LogTimeRequest>,
) -> Response {
    let ((target, viewer), actor) = match scope(&params).and_then(|scope| Ok((scope, question_actor(req.actor)?))) {
        Ok(parsed) => parsed,
        Err(resp) => return *resp,
    };
    let new = NewTime {
        minutes: req.minutes,
        day: &req.day,
        note: &req.note,
        dry_run: req.dry_run,
    };
    let logged = time::log(&state, &target, &viewer, number, &actor, new, API_LOCALE).await;
    written(number, logged)
}

pub(super) async fn handler_time_edit(
    State(state): State<Arc<TrackerState>>,
    Path((issue, id)): Path<(u64, String)>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<EditTimeRequest>,
) -> Response {
    let ((target, viewer), actor) = match scope(&params).and_then(|scope| Ok((scope, question_actor(req.actor)?))) {
        Ok(parsed) => parsed,
        Err(resp) => return *resp,
    };
    let edit = TimeEdit {
        minutes: req.minutes,
        day: req.day.as_deref(),
        note: req.note.as_deref(),
        dry_run: req.dry_run,
    };
    let at = TimeRef { issue, id: &id };
    written(
        issue,
        time::edit(&state, &target, &viewer, at, &actor, edit, API_LOCALE).await,
    )
}

pub(super) async fn handler_time_delete(
    State(state): State<Arc<TrackerState>>,
    Path((issue, id)): Path<(u64, String)>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<DeleteTimeRequest>,
) -> Response {
    let ((target, viewer), actor) = match scope(&params).and_then(|scope| Ok((scope, question_actor(req.actor)?))) {
        Ok(parsed) => parsed,
        Err(resp) => return *resp,
    };
    let at = TimeRef { issue, id: &id };
    written(
        issue,
        time::delete(&state, &target, &viewer, at, &actor, req.dry_run, API_LOCALE).await,
    )
}
