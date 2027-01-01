//! Milestone handlers.

use super::dto::milestone_summary;
use super::listing::IssueListings;
use super::*;
use crate::domain::milestone::IssuesRead;
use crate::storage::milestones::MilestoneMeta;
use axum::Extension;
use gitquarry_wire::without_contents;
use std::collections::BTreeSet;

// ---- milestones ----

/// Takes the counters of `milestones` from the issues themselves, which may come
/// from [`IssueListings`], as `viewer` may see them. If the issues can't be read
/// they stay the stored ones, which count the public issues alone.
async fn reconcile(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    listings: &IssueListings,
    milestones: &mut [MilestoneMeta],
) {
    let listing = match listings.issues(state, target, viewer).await {
        Ok(listing) => listing,
        Err(e) => {
            tracing::warn!(target: "gitquarry_tracker::milestone", error = %without_contents(&e), "couldn't read the issues, showing the stored milestone counts");
            return;
        }
    };
    let unreadable = listing.unreadable_unfiltered();
    let read = if unreadable > 0 {
        // Counting without the issues left out would store a number that is
        // wrong over one that may be right.
        tracing::warn!(target: "gitquarry_tracker::milestone", repo = %target.uid, unreadable, "some issues can't be read, showing the stored milestone counts");
        IssuesRead::Partial
    } else if listing.fresh {
        IssuesRead::Fresh
    } else {
        IssuesRead::Kept
    };
    milestone::reconcile(state, target, viewer, milestones, listing.unfiltered(), read).await;
}

/// Adds to each of `milestones` the time of the issues on it that `viewer` may see,
/// both read through [`IssueListings`].
async fn add_time(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    listings: &IssueListings,
    milestones: &mut [MilestoneSummaryDto],
) -> Result<()> {
    let listing = listings.issues(state, target, viewer).await?;
    let asked: BTreeSet<u64> = milestones.iter().map(|milestone| milestone.number).collect();
    let on_them = listing
        .visible_to(viewer)
        .filter(|issue| issue.milestone.is_some_and(|number| asked.contains(&number)));
    let numbers = on_them.clone().map(|issue| issue.number);
    let spent = listing.time_spent(state, target, numbers).await?;
    let totals = milestone::time_totals(on_them, &spent);
    // An issue that can't be parsed may be on any of them.
    let damaged = listing.unreadable_to(viewer) > 0;
    for milestone in milestones {
        let total = totals.get(&milestone.number).copied().unwrap_or_default();
        milestone.time = Some(MilestoneTimeDto {
            spent: total.spent,
            estimated: total.estimated,
            without_estimate: total.without_estimate,
            partial: total.partial || damaged,
        });
    }
    Ok(())
}

/// The counters are the stored ones, of the public issues alone, unless asked
/// with `?reconcile` ([`reconcile`]). [`MILESTONE_TIME_PARAM`] adds the time of each
/// ([`add_time`]), and fails if it can't be read. The milestones left out are counted in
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
    let viewer = match viewer_from(&params) {
        Ok(viewer) => viewer,
        Err(resp) => return *resp,
    };
    let mut milestones = match milestone::list(&state, &target).await {
        Ok(milestones) => milestones,
        Err(e) => return error_response(e),
    };
    if params.contains_key("reconcile") {
        reconcile(&state, &target, &viewer, &listings, &mut milestones.items).await;
    }
    let unreadable = milestones.unreadable;
    let mut listed: Vec<_> = milestones.items.into_iter().map(milestone_summary).collect();
    if params.contains_key(MILESTONE_TIME_PARAM)
        && let Err(e) = add_time(&state, &target, &viewer, &listings, &mut listed).await
    {
        return error_response(e);
    }
    gitquarry_wire::with_unreadable(Json(listed).into_response(), unreadable)
}

/// Its counters and its time are as in [`handler_milestone_list`].
pub(super) async fn handler_milestone_get(
    State(state): State<Arc<TrackerState>>,
    Extension(listings): Extension<Arc<IssueListings>>,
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
    match milestone::get(&state, &target, number).await {
        Ok(Some(mut m)) => {
            if params.contains_key("reconcile") {
                reconcile(&state, &target, &viewer, &listings, std::slice::from_mut(&mut m)).await;
            }
            let mut summary = milestone_summary(m);
            if params.contains_key(MILESTONE_TIME_PARAM)
                && let Err(e) = add_time(&state, &target, &viewer, &listings, std::slice::from_mut(&mut summary)).await
            {
                return error_response(e);
            }
            Json(summary).into_response()
        }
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
