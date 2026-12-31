//! Milestone handlers.

use super::dto::milestone_summary;
use super::listing::IssueListings;
use super::*;
use axum::Extension;
use gitquarry_wire::without_contents;

// ---- milestones ----

/// `?reconcile` takes the counters from the issues themselves, which may
/// come from [`IssueListings`]; without it, or when an issue can't be read,
/// they are the stored ones. Either way they count every issue, whoever the
/// viewer is. The milestones left out are counted in
/// [`gitquarry_wire::UNREADABLE_HEADER`].
pub(super) async fn handler_milestone_list(
    State(state): State<Arc<TrackerState>>,
    Extension(listings): Extension<Arc<IssueListings>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let mut milestones = match milestone::list(&state, &target).await {
        Ok(milestones) => milestones,
        Err(e) => return error_response(e),
    };
    if params.contains_key("reconcile") {
        match listings.issues(&state, &target).await {
            // Counting without the issues left out would store a number that
            // is wrong over one that may be right.
            Ok(listing) if listing.unreadable_unfiltered() > 0 => {
                tracing::warn!(target: "gitquarry_tracker::milestone", repo = %target.uid, unreadable = listing.unreadable_unfiltered(), "some issues can't be read, showing the stored milestone counts");
            }
            Ok(listing) => {
                milestone::reconcile(
                    &state,
                    &target,
                    &mut milestones.items,
                    listing.unfiltered(),
                    listing.fresh,
                )
                .await;
            }
            Err(e) => {
                tracing::warn!(target: "gitquarry_tracker::milestone", error = %without_contents(&e), "couldn't read the issues, showing the stored milestone counts");
            }
        }
    }
    let unreadable = milestones.unreadable;
    let listed: Vec<_> = milestones.items.into_iter().map(milestone_summary).collect();
    gitquarry_wire::with_unreadable(Json(listed).into_response(), unreadable)
}

pub(super) async fn handler_milestone_get(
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

pub(super) async fn handler_milestone_create(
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

pub(super) async fn handler_milestone_edit(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<EditMilestoneRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let expected_version = match validate::validate_version(req.expected_version.as_deref()) {
        Ok(version) => version,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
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
            expected_version,
        },
        API_LOCALE,
    )
    .await
    {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_milestone_close(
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

pub(super) async fn handler_milestone_reopen(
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
