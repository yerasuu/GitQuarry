//! Handlers for what an account chooses to be told of an issue.

use super::questions::{bad_request, scope};
use super::*;
use crate::domain::issue::subscription;
use crate::storage::issue_questions::Person;

/// Without the account there is nothing to answer, so it is refused and never taken
/// for somebody who chose nothing.
fn account_from(params: &HashMap<String, String>) -> Result<Uid, Box<Response>> {
    let raw = params.get(ACCOUNT_PARAM).map_or("", String::as_str);
    validate::validate_uid(raw).map_err(|e| bad_request(&e))
}

fn person_from(username: String, uid: &Uid) -> Result<Person, Box<Response>> {
    actor_from(&username)?;
    let uid = validate::validate_uid(uid.as_str()).map_err(|e| bad_request(&e))?;
    Ok(Person { username, uid })
}

pub(super) async fn handler_subscription_get(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let ((target, viewer), account) = match scope(&params).and_then(|scope| Ok((scope, account_from(&params)?))) {
        Ok(parsed) => parsed,
        Err(resp) => return *resp,
    };
    match subscription::get(&state, &target, &viewer, number, &account, API_LOCALE).await {
        Ok(state) => Json(SubscriptionDto { state }).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_subscription_set(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<SetSubscriptionRequest>,
) -> Response {
    let parsed = scope(&params).and_then(|scope| Ok((scope, person_from(req.username, &req.uid)?)));
    let ((target, viewer), person) = match parsed {
        Ok(parsed) => parsed,
        Err(resp) => return *resp,
    };
    let chosen = (&person, req.state);
    match subscription::set(&state, &target, &viewer, number, chosen, req.dry_run, API_LOCALE).await {
        Ok(()) => Json(SubscriptionDto { state: req.state }).into_response(),
        Err(e) => error_response(e),
    }
}
