use super::{IssueNumber, no_such_issue};
use crate::api::auth::ApiPrincipal;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::merges::{self, LinkedMerge};
use crate::api::repos::RepoUid;
use crate::api::resource::Operation;
use crate::api::tracker::{Gate, tracker_error};
use crate::app::AppContext;
use crate::tracker_client;
use axum::Json;
use axum::extract::State;
use serde::Serialize;
use std::sync::Arc;

/// Newest first and never paged, since the tracker caps them.
#[derive(Debug, Serialize)]
pub(in crate::api) struct IssueMerges {
    items: Vec<LinkedMerge>,
    unreadable: usize,
}

/// `GET /_api/v1/repos/{uid}/issues/{number}/merges`. Refused outright to a
/// token that can't read merge requests: even an empty list would tell it
/// whether the issue has any.
pub(in crate::api) async fn list_merges(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
) -> Result<Json<IssueMerges>, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    if !gate.reads_merge_requests {
        return Err(
            ApiError::new(ErrorCode::Forbidden, "this token can't read the repo's merge requests")
                .with_hint("use a token that also has `merge_requests:read` and no path list for this repo"),
        );
    }
    let links =
        tracker_client::linked_merge_requests(gate.link, &gate.target.resolved.uid, &gate.viewer, number.get()?)
            .await
            .map_err(|e| tracker_error(&e))?
            .ok_or_else(no_such_issue)?;
    let (items, unreadable) = merges::linked(&ctx, &gate.target, links).await?;
    Ok(Json(IssueMerges { items, unreadable }))
}
