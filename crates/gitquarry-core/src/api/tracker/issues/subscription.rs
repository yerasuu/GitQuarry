use super::{IssueNumber, no_such_issue};
use crate::api::auth::ApiPrincipal;
use crate::api::error::ApiError;
use crate::api::repos::RepoUid;
use crate::api::resource::Operation;
use crate::api::tracker::{Gate, tracker_error};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::tracker_client;
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use gitquarry_wire::tracker::{SetSubscriptionRequest, Subscription, SubscriptionDto};
use serde::Deserialize;
use std::sync::Arc;

/// `GET /_api/v1/repos/{uid}/issues/{number}/subscription`: what the token's owner is
/// told of the issue, never who else follows it.
pub(in crate::api) async fn view_subscription(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
) -> Result<Json<SubscriptionDto>, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    let (number, repo_uid) = (number.get()?, &gate.target.resolved.uid);
    let account = &principal.user().uid;
    let held = tracker_client::subscription(gate.link, repo_uid, &gate.viewer, number, account).await;
    held.map_err(|e| tracker_error(&e))?.map(Json).ok_or_else(no_such_issue)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    state: Subscription,
}

/// `PATCH /_api/v1/repos/{uid}/issues/{number}/subscription`: subscribes the token's
/// owner, mutes the issue for them or takes either back. Reading the issue is enough
/// on the repo, and it gives access to nothing.
pub(in crate::api) async fn set_subscription(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open_for_reader(&ctx, &principal, uid).await?;
    let number = number.get()?;
    let (ctx, principal, gate) = (&*ctx, &principal, &gate);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            gate.target.require_unarchived()?;
            let input: Input = parse(&body)?;
            let request = SetSubscriptionRequest {
                username: gate.actor(principal).to_string(),
                uid: principal.user().uid.clone(),
                state: input.state,
                dry_run: mode == Mode::DryRun,
            };
            let repo_uid = &gate.target.resolved.uid;
            let held = tracker_client::set_subscription(gate.link, repo_uid, &gate.viewer, number, &request)
                .await
                .map_err(|e| tracker_error(&e))?;
            if mode == Mode::Apply {
                let detail = Some(held.state.as_str().to_string());
                gate.record(ctx, principal, "issue.subscription", &format!("#{number}"), detail)
                    .await;
            }
            Ok(Json(held).into_response())
        })
        .await;
    Ok(response)
}
