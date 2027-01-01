//! Board handlers: columns and cards.

use super::dto::{board_dto, card_ref_from};
use super::*;
use crate::domain::board as domain_board;

// ---- board ----

pub(super) async fn handler_board_get(
    State(state): State<Arc<TrackerState>>,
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
    match domain_board::get(&state, &target, &viewer).await {
        Ok((board, _etag)) => Json(board_dto(board)).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_board_add_column(
    State(state): State<Arc<TrackerState>>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<AddBoardColumnRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match domain_board::add_column(&state, &target, &req.name).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_board_replace_columns(
    State(state): State<Arc<TrackerState>>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<ReplaceBoardColumnsRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let viewer = match viewer_from(&params) {
        Ok(viewer) => viewer,
        Err(resp) => return *resp,
    };
    match domain_board::replace_columns(&state, &target, &viewer, &req.expected, req.columns, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_board_rename_column(
    State(state): State<Arc<TrackerState>>,
    Path(column_index): Path<usize>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<RenameBoardColumnRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match domain_board::rename_column(&state, &target, column_index, &req.name, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_board_reorder_column(
    State(state): State<Arc<TrackerState>>,
    Path(column_index): Path<usize>,
    Query(params): Query<HashMap<String, String>>,
    Json(direction): Json<ReorderDirection>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let result = match direction {
        ReorderDirection::Up => domain_board::move_column_up(&state, &target, column_index, API_LOCALE).await,
        ReorderDirection::Down => domain_board::move_column_down(&state, &target, column_index, API_LOCALE).await,
    };
    match result {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_board_column_settings(
    State(state): State<Arc<TrackerState>>,
    Path(column_index): Path<usize>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<BoardColumnSettingsRequest>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match domain_board::set_column_settings(
        &state,
        &target,
        column_index,
        req.bound_state.as_deref(),
        req.wip_limit,
        API_LOCALE,
    )
    .await
    {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_board_remove_column(
    State(state): State<Arc<TrackerState>>,
    Path(column_index): Path<usize>,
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
    match domain_board::remove_column(&state, &target, &viewer, column_index, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_board_add_card(
    State(state): State<Arc<TrackerState>>,
    Path(column_index): Path<usize>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<AddBoardCardRequest>,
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
    match domain_board::add_card(
        &state,
        &target,
        &viewer,
        column_index,
        card_ref_from(req.card),
        actor,
        API_LOCALE,
    )
    .await
    {
        Ok(added) => Json(MoveBoardCardResponse {
            ok: added.cas == s3db::Cas::Ok,
            transitioned: added.transition.map(|t| TransitionedIssueDto {
                number: t.number,
                state: t.state,
            }),
        })
        .into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_board_move_card(
    State(state): State<Arc<TrackerState>>,
    Path(card_id): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(req): Json<MoveBoardCardRequest>,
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
    match domain_board::move_card_to_position(
        &state,
        &target,
        &viewer,
        card_id,
        domain_board::CardPlace {
            column: req.to_column_index,
            position: req.to_position,
        },
        actor,
        API_LOCALE,
    )
    .await
    {
        Ok(moved) => Json(MoveBoardCardResponse {
            ok: moved.cas == s3db::Cas::Ok,
            transitioned: moved.transition.map(|t| TransitionedIssueDto {
                number: t.number,
                state: t.state,
            }),
        })
        .into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_board_reorder_card(
    State(state): State<Arc<TrackerState>>,
    Path(card_id): Path<u64>,
    Query(params): Query<HashMap<String, String>>,
    Json(direction): Json<ReorderDirection>,
) -> Response {
    let target = match target_from(&params) {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let viewer = match viewer_from(&params) {
        Ok(viewer) => viewer,
        Err(resp) => return *resp,
    };
    let result = match direction {
        ReorderDirection::Up => domain_board::move_card_up(&state, &target, &viewer, card_id, API_LOCALE).await,
        ReorderDirection::Down => domain_board::move_card_down(&state, &target, &viewer, card_id, API_LOCALE).await,
    };
    match result {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}

pub(super) async fn handler_board_remove_card(
    State(state): State<Arc<TrackerState>>,
    Path(card_id): Path<u64>,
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
    match domain_board::remove_card(&state, &target, &viewer, card_id, API_LOCALE).await {
        Ok(cas) => Json(cas == s3db::Cas::Ok).into_response(),
        Err(e) => error_response(e),
    }
}
