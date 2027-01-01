//! Issue handlers: list/get/create/edit/change/relations/close/reopen and
//! state/field id lookups.

use super::dto::{issue_ref_dto, issue_refs_dto, issue_summary, merge_request_issues_dto};
use super::listing::IssueListings;
use super::*;
use crate::storage::issues::IssueMeta;
use axum::Extension;

// ---- issues ----

fn number_param(params: &HashMap<String, String>, name: &str) -> Result<Option<u64>, Box<Response>> {
    params
        .get(name)
        .map(|raw| raw.parse())
        .transpose()
        .map_err(|_| Box::new(json_error(StatusCode::BAD_REQUEST, format!("invalid {name}"))))
}

/// `?numbers=1,2,3` reads only those issues, each with one get, instead of
/// every issue of the repo: what a board needs for its cards. Without it
/// the answer may come from [`IssueListings`]. The issues left out for not
/// parsing are counted in [`gitquarry_wire::UNREADABLE_HEADER`] for a viewer
/// who sees every issue.
///
/// `status`, `milestone=N` and `q` (a number's first digits or part of a
/// title, ignoring case) narrow either, and `limit` keeps the first that
/// match, so a caller after a few issues isn't sent every body in the repo.
/// `brief=1` leaves every `body` empty, for one that only shows titles.
pub(super) async fn handler_issue_list(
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
    let status_filter = params.get("status").and_then(|s| match s.as_str() {
        "open" => Some(IssueStatus::Open),
        "closed" => Some(IssueStatus::Closed),
        _ => None,
    });
    let numbers = match params.get("numbers").map(|raw| validate::validate_issue_numbers(raw)) {
        Some(Ok(numbers)) => Some(numbers),
        Some(Err(e)) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
        None => None,
    };
    let (milestone, limit) = match (number_param(&params, "milestone"), number_param(&params, "limit")) {
        (Ok(milestone), Ok(limit)) => (milestone, limit.map_or(usize::MAX, |limit| limit as usize)),
        (Err(resp), _) | (_, Err(resp)) => return *resp,
    };
    let brief = params.contains_key("brief");
    let q = params.get("q").map(|q| q.to_lowercase()).filter(|q| !q.is_empty());
    let states = match issue::workflow_states(&state, &target).await {
        Ok(states) => states,
        Err(e) => return error_response(e),
    };
    let wanted = |issue: &IssueMeta| {
        status_filter.is_none_or(|status| issue.status(&states) == status)
            && milestone.is_none_or(|number| issue.milestone == Some(number))
            && q.as_ref()
                .is_none_or(|q| issue.number.to_string().starts_with(q) || issue.title.to_lowercase().contains(q))
    };
    let summary = |issue: IssueMeta| {
        let mut summary = issue_summary(issue, &states);
        if brief {
            summary.body = String::new();
        }
        summary
    };
    let listed = match numbers {
        Some(numbers) => issue::get_many(&state, &target, &viewer, &numbers).await.map(|found| {
            let issues = found
                .issues
                .into_iter()
                .filter(|issue| wanted(issue))
                .take(limit)
                .map(summary)
                .collect::<Vec<_>>();
            (issues, found.unreadable.len())
        }),
        None => listings.issues(&state, &target, &viewer).await.map(|listing| {
            let issues = listing
                .visible_to(&viewer)
                .filter(|issue| wanted(issue))
                .take(limit)
                .map(|issue| summary(listing.told(&viewer, issue)))
                .collect();
            (issues, listing.unreadable_to(&viewer))
        }),
    };
    match listed {
        Ok((issues, unreadable)) => gitquarry_wire::with_unreadable(Json(issues).into_response(), unreadable),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_state_ids(
    State(state): State<Arc<TrackerState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match issue::state_ids_in_use(&state, &target).await {
        Ok(ids) => Json(ids).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_field_ids(
    State(state): State<Arc<TrackerState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match issue::field_ids_in_use(&state, &target).await {
        Ok(ids) => Json(ids).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_get(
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
    let states = match issue::workflow_states(&state, &target).await {
        Ok(states) => states,
        Err(e) => return error_response(e),
    };
    match issue::get_versioned(&state, &target, &viewer, number).await {
        Ok(Some((issue, version))) => Json(IssueSummary {
            version: Some(version),
            ..issue_summary(issue, &states)
        })
        .into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such issue"),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_create(
    State(state): State<Arc<TrackerState>>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<CreateIssueRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let viewer = match viewer_from(&params) {
        Ok(viewer) => viewer,
        Err(resp) => return *resp,
    };
    let actor = match actor_from(&req.actor) {
        Ok(actor) => actor,
        Err(resp) => return *resp,
    };
    let actor_uid = match actor_uid_from(req.actor_uid) {
        Ok(uid) => uid,
        Err(resp) => return *resp,
    };
    let states = match issue::workflow_states(&state, &target).await {
        Ok(states) => states,
        Err(e) => return error_response(e),
    };
    let new = issue::NewIssue {
        title: &req.title,
        body: &req.body,
        author: actor,
        author_uid: actor_uid.as_ref(),
        fields: issue::IssueFields {
            priority: req.priority.as_deref(),
            kind: req.kind.as_deref(),
        },
        parent: req.parent,
        labels: &req.labels,
        assignees: &req.assignees,
        milestone: req.milestone,
        estimate: req.estimate,
        confidential: req.confidential,
    };
    match issue::create_issue(&state, &target, &viewer, new, API_LOCALE).await {
        Ok(issue) => Json(issue_summary(issue, &states)).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_edit(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<EditIssueRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let viewer = match viewer_from(&params) {
        Ok(viewer) => viewer,
        Err(resp) => return *resp,
    };
    let actor = match actor_from(&req.actor) {
        Ok(actor) => actor,
        Err(resp) => return *resp,
    };
    let expected_version = match validate::validate_version(req.expected_version.as_deref()) {
        Ok(version) => version,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let edit = issue::IssueEdit {
        actor,
        title: &req.title,
        body: &req.body,
        labels_csv: &req.labels_csv,
        assignees_csv: &req.assignees_csv,
        milestone: req.milestone,
        fields: issue::IssueFields {
            priority: req.priority.as_deref(),
            kind: req.kind.as_deref(),
        },
        expected_version,
    };
    let more = issue::OptionalEdit {
        parent: req.parent,
        time_estimate: req.time_estimate,
        confidential: req.confidential,
    };
    match issue::edit_with(&state, &target, &viewer, number, edit, more, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_change(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<IssueChangeRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let viewer = match viewer_from(&params) {
        Ok(viewer) => viewer,
        Err(resp) => return *resp,
    };
    let actor = match actor_from(&req.actor) {
        Ok(actor) => actor,
        Err(resp) => return *resp,
    };
    let confirmed = match validate::validate_version(req.confirmed_version.as_deref()) {
        Ok(version) => version,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let change = match &req.change {
        IssueFieldChange::AddLabel(name) => issue::IssueChange::AddLabel(name),
        IssueFieldChange::RemoveLabel(name) => issue::IssueChange::RemoveLabel(name),
        IssueFieldChange::SetAssignee(username) => issue::IssueChange::SetAssignee(username.as_deref()),
        IssueFieldChange::SetMilestone(number) => issue::IssueChange::SetMilestone(*number),
        IssueFieldChange::SetLabels(names) => issue::IssueChange::SetLabels(names),
        IssueFieldChange::SetAssignees(usernames) => issue::IssueChange::SetAssignees(usernames),
        IssueFieldChange::SetPriority(id) => issue::IssueChange::SetPriority(id.as_deref()),
        IssueFieldChange::SetKind(id) => issue::IssueChange::SetKind(id.as_deref()),
        IssueFieldChange::SetEstimate(points) => issue::IssueChange::SetEstimate(*points),
        IssueFieldChange::SetTimeEstimate(minutes) => issue::IssueChange::SetTimeEstimate(*minutes),
        IssueFieldChange::SetParent(number) => issue::IssueChange::SetParent(*number),
        IssueFieldChange::SetConfidential(confidential) => issue::IssueChange::SetConfidential {
            confidential: *confidential,
            confirmed,
        },
    };
    match issue::change(&state, &target, &viewer, number, actor, change, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_relations(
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
    match issue::relations(&state, &target, &viewer, number).await {
        Ok(Some(relations)) => Json(IssueRelationsDto {
            ancestors: relations.ancestors.into_iter().map(issue_ref_dto).collect(),
            children: issue_refs_dto(relations.children),
            blocked_by: relations.blocked_by.into_iter().map(issue_ref_dto).collect(),
            blocks: relations.blocks.into_iter().map(issue_ref_dto).collect(),
            related: relations.related.into_iter().map(issue_ref_dto).collect(),
            related_unreadable: relations.related_unreadable,
            mentioned_in: issue_refs_dto(relations.mentioned_in),
            unreadable: relations.unreadable,
        })
        .into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such issue"),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_merge_request_mentions(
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
    match issue::merge_request_mentions(&state, &target, &viewer, number).await {
        Ok(mentions) => Json(MergeRequestMentionsDto {
            mentioned_in: issue_refs_dto(mentions.mentioned_in),
            unreadable: mentions.unreadable,
        })
        .into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_merge_request_issues(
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
    match issue::merge_request_issues(&state, &target, &viewer, number).await {
        Ok(Some(linked)) => Json(merge_request_issues_dto(linked)).into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such merge request"),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_merge_request_edit_issues(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<EditMergeRequestIssuesRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let viewer = match viewer_from(&params) {
        Ok(viewer) => viewer,
        Err(resp) => return *resp,
    };
    let actor = match actor_from(&req.actor) {
        Ok(actor) => actor,
        Err(resp) => return *resp,
    };
    let edit = issue::MergeLinksEdit {
        actor,
        add: &req.add,
        remove: &req.remove,
        dry_run: req.dry_run,
    };
    match issue::edit_merge_request_issues(&state, &target, &viewer, number, edit, API_LOCALE).await {
        Ok(linked) => Json(merge_request_issues_dto(linked)).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_merge_requests(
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
    match issue::linked_merge_requests(&state, &target, &viewer, number).await {
        Ok(Some(linked)) => Json(linked).into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such issue"),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_edit_relations(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<EditIssueRelationsRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let viewer = match viewer_from(&params) {
        Ok(viewer) => viewer,
        Err(resp) => return *resp,
    };
    let actor = match actor_from(&req.actor) {
        Ok(actor) => actor,
        Err(resp) => return *resp,
    };
    let edit = issue::RelationsEdit {
        actor,
        parent: req.parent,
        blocks: &req.blocks,
        blocked_by: &req.blocked_by,
        estimate: req.estimate,
        is_moderator: req.is_moderator,
    };
    match issue::edit_relations(&state, &target, &viewer, number, edit, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

fn related_dto(related: issue::RelatedIssues) -> RelatedIssuesDto {
    RelatedIssuesDto {
        issues: related.issues.into_iter().map(issue_ref_dto).collect(),
        unreadable: related.unreadable,
    }
}

pub(super) async fn handler_issue_related(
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
    match issue::related(&state, &target, &viewer, number).await {
        Ok(Some(related)) => Json(related_dto(related)).into_response(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such issue"),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_edit_related(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<EditRelatedIssuesRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let viewer = match viewer_from(&params) {
        Ok(viewer) => viewer,
        Err(resp) => return *resp,
    };
    let actor = match actor_from(&req.actor) {
        Ok(actor) => actor,
        Err(resp) => return *resp,
    };
    let edit = issue::RelatedEdit {
        actor,
        is_moderator: req.is_moderator,
        add: &req.add,
        remove: &req.remove,
        dry_run: req.dry_run,
    };
    match issue::edit_related(&state, &target, &viewer, number, edit, API_LOCALE).await {
        Ok(related) => Json(related_dto(related)).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_close(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<CloseIssueRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let viewer = match viewer_from(&params) {
        Ok(viewer) => viewer,
        Err(resp) => return *resp,
    };
    let actor = match actor_from(&req.actor) {
        Ok(actor) => actor,
        Err(resp) => return *resp,
    };
    match issue::close(&state, &target, &viewer, number, actor, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_reopen(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<ReopenIssueRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let viewer = match viewer_from(&params) {
        Ok(viewer) => viewer,
        Err(resp) => return *resp,
    };
    let actor = match actor_from(&req.actor) {
        Ok(actor) => actor,
        Err(resp) => return *resp,
    };
    match issue::reopen(&state, &target, &viewer, number, actor, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_transition(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<TransitionIssueRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let viewer = match viewer_from(&params) {
        Ok(viewer) => viewer,
        Err(resp) => return *resp,
    };
    let actor = match actor_from(&req.actor) {
        Ok(actor) => actor,
        Err(resp) => return *resp,
    };
    match issue::transition(&state, &target, &viewer, number, &req.state, actor, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_flag(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<IssueFlagRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let viewer = match viewer_from(&params) {
        Ok(viewer) => viewer,
        Err(resp) => return *resp,
    };
    let actor = match actor_from(&req.actor) {
        Ok(actor) => actor,
        Err(resp) => return *resp,
    };
    let expected_version = match validate::validate_version(req.expected_version.as_deref()) {
        Ok(version) => version,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let change = issue::FlagChange {
        actor,
        is_moderator: req.is_moderator,
        flag: match req.flag {
            IssueFlagDto::Locked => issue::IssueFlag::Locked,
            IssueFlagDto::Pinned => issue::IssueFlag::Pinned,
        },
        enabled: req.enabled,
        expected_version,
    };
    match issue::set_flag(&state, &target, &viewer, number, change, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}
