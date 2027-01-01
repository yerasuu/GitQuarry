//! Issue-comment handlers.

use super::dto::comment_dto;
use super::*;

pub(super) async fn handler_issue_comments_list(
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
    match issue::list_readable_comments(&state, &target, &viewer, number).await {
        Ok(Some(listed)) => {
            let comments: Vec<_> = listed
                .items
                .into_iter()
                .map(|(id, c, version)| comment_dto(id, c, version))
                .collect();
            gitquarry_wire::with_unreadable(Json(comments).into_response(), listed.unreadable)
        }
        Ok(None) => json_error(StatusCode::NOT_FOUND, "no such issue"),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_comment_add(
    State(state): State<Arc<TrackerState>>,
    Path(number): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<AddIssueCommentRequest>,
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
    let actor = issue::Requester {
        username: actor,
        uid: actor_uid.as_ref(),
        is_moderator: req.is_moderator,
    };
    match issue::add_comment_as(&state, &target, &viewer, number, actor, &req.body, API_LOCALE).await {
        Ok((id, comment, version)) => Json(comment_dto(id, comment, version)).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_comment_edit(
    State(state): State<Arc<TrackerState>>,
    Path((number, comment_id)): Path<(u64, String)>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<EditIssueCommentRequest>,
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
    let actor = issue::Requester {
        username: actor,
        uid: actor_uid.as_ref(),
        is_moderator: req.is_moderator,
    };
    let expected_version = match validate::validate_version(req.expected_version.as_deref()) {
        Ok(version) => version,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let edit = issue::CommentEdit {
        body: &req.body,
        expected_version,
    };
    let comment = issue::CommentRef {
        issue: number,
        id: &comment_id,
    };
    match issue::edit_comment(&state, &target, &viewer, comment, actor, edit, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_issue_comment_delete(
    State(state): State<Arc<TrackerState>>,
    Path((number, comment_id)): Path<(u64, String)>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<DeleteIssueCommentRequest>,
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
    let actor = issue::Requester {
        username: actor,
        uid: actor_uid.as_ref(),
        is_moderator: req.is_moderator,
    };
    let comment = issue::CommentRef {
        issue: number,
        id: &comment_id,
    };
    match issue::delete_comment(&state, &target, &viewer, comment, actor, API_LOCALE).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => error_response(e),
    }
}
