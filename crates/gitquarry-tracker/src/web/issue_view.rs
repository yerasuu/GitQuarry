//! One filtered, sorted page of a repo's issues, cut here so the loopback
//! answer carries only what the web UI's issue list or the API's shows.

use super::dto::issue_summary;
use super::listing::{IssueListings, Listing};
use super::*;
use crate::storage::issues::IssueMeta;
use axum::Extension;

/// Bounds how many bodies one answer can carry.
const MAX_PAGE_SIZE: usize = 100;

pub(super) async fn handler_issue_view(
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
    let request: IssueViewRequest = match params.get("view").map(|raw| serde_json::from_str(raw)) {
        Some(Ok(request)) => request,
        Some(Err(e)) => return json_error(StatusCode::BAD_REQUEST, format!("invalid ?view=: {e}")),
        None => return json_error(StatusCode::BAD_REQUEST, "missing ?view="),
    };
    let states = match issue::workflow_states(&state, &target).await {
        Ok(states) => states,
        Err(e) => return error_response(e),
    };
    match listings.issues(&state, &target, &viewer).await {
        Ok(listing) => Json(IssueViewPage {
            unreadable: listing.unreadable_to(&viewer),
            ..cut(&listing, &viewer, &states, &request)
        })
        .into_response(),
        Err(e) => error_response(e),
    }
}

fn cut(listing: &Listing, viewer: &Viewer, states: &[WorkflowState], request: &IssueViewRequest) -> IssueViewPage {
    let all = listing.visible_to(viewer);
    let pinned = all
        .clone()
        .filter(|issue| issue.pinned && issue.status(states) == IssueStatus::Open)
        .take(MAX_PINNED_ISSUES)
        .map(|issue| IssueRefDto {
            number: issue.number,
            title: issue.title.clone(),
            status: gitquarry_wire::tracker::IssueStatus::Open,
            kind: issue.kind.clone(),
            child: None,
            confidential: issue.confidential,
        })
        .collect();

    let words: Vec<String> = request.text.iter().map(|word| word.to_ascii_lowercase()).collect();
    let mut matched: Vec<(&IssueMeta, IssueStatus)> = all
        .filter(|issue| !request.matches_nothing && keeps(request, &words, issue))
        .map(|issue| (issue, issue.status(states)))
        .collect();
    let open = matched
        .iter()
        .filter(|(_, status)| *status == IssueStatus::Open)
        .count();
    let closed = matched.len() - open;
    let listed = request.status.map(|status| match status {
        gitquarry_wire::tracker::IssueStatus::Open => IssueStatus::Open,
        gitquarry_wire::tracker::IssueStatus::Closed => IssueStatus::Closed,
    });
    matched.retain(|(_, status)| listed.is_none_or(|listed| *status == listed));
    match &request.sort {
        IssueViewSort::Newest => {}
        IssueViewSort::Oldest => matched.reverse(),
        IssueViewSort::Updated => matched.sort_by(|(a, _), (b, _)| b.updated_at.cmp(&a.updated_at)),
        IssueViewSort::Priority(order) => matched.sort_by_key(|(issue, _)| {
            issue
                .priority
                .as_ref()
                .and_then(|id| order.iter().position(|listed| listed == id))
                .unwrap_or(usize::MAX)
        }),
    }

    let size = request.page_size.clamp(1, MAX_PAGE_SIZE);
    let page = request.page.clamp(1, matched.len().div_ceil(size).max(1));
    let issues = matched
        .into_iter()
        .skip(request.offset.unwrap_or((page - 1) * size))
        .take(size)
        .map(|(issue, _)| issue_summary(listing.told(viewer, issue), states))
        .collect();
    IssueViewPage {
        open,
        closed,
        page,
        issues,
        pinned,
        unreadable: 0,
    }
}

fn keeps(request: &IssueViewRequest, words: &[String], issue: &IssueMeta) -> bool {
    let value = |filter: &Option<IssueValueFilter<String>>, held: Option<&String>| match filter {
        None => true,
        Some(IssueValueFilter::Unset) => held.is_none(),
        Some(IssueValueFilter::Is(id)) => held == Some(id),
    };
    request
        .numbers
        .as_ref()
        .is_none_or(|numbers| numbers.contains(&issue.number))
        && (!request.confidential || issue.confidential)
        && request.labels.iter().all(|label| issue.labels.contains(label))
        && (!request.no_label || issue.labels.is_empty())
        && match &request.assignee {
            None => true,
            Some(IssueValueFilter::Unset) => issue.assignees.is_empty(),
            Some(IssueValueFilter::Is(name)) => issue.assignees.contains(name),
        }
        && match &request.milestone {
            None => true,
            Some(IssueValueFilter::Unset) => issue.milestone.is_none(),
            Some(IssueValueFilter::Is(numbers)) => issue.milestone.is_some_and(|number| numbers.contains(&number)),
        }
        && request.author.as_ref().is_none_or(|author| issue.author == *author)
        && value(&request.priority, issue.priority.as_ref())
        && value(&request.kind, issue.kind.as_ref())
        && words.iter().all(|word| {
            issue.title.to_ascii_lowercase().contains(word) || issue.body.to_ascii_lowercase().contains(word)
        })
}
