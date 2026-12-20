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
    match issue::list_comments(&state, &target, number).await {
        Ok(comments) => Json(
            comments
                .into_iter()
                .map(|(id, c)| comment_dto(id, c))
                .collect::<Vec<_>>(),
        )
        .into_response(),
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
    match issue::add_comment(&state, &target, number, &req.actor, &req.body, API_LOCALE).await {
        Ok(()) => StatusCode::OK.into_response(),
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
    match issue::edit_comment(&state, &target, number, &comment_id, &req.actor, &req.body, API_LOCALE).await {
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
    match issue::delete_comment(
        &state,
        &target,
        number,
        &comment_id,
        &req.actor,
        req.is_moderator,
        API_LOCALE,
    )
    .await
    {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => error_response(e),
    }
}
