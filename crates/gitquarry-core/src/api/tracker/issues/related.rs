use super::{IssueNumber, Status, no_such_issue};
use crate::api::auth::ApiPrincipal;
use crate::api::error::ApiError;
use crate::api::repos::RepoUid;
use crate::api::resource::Operation;
use crate::api::tracker::{Gate, tracker_error};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::tracker_client;
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use gitquarry_wire::tracker::{EditRelatedIssuesRequest, RelatedIssuesDto};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Serialize)]
struct RelatedIssue {
    number: u64,
    title: String,
    status: Status,
    kind: Option<String>,
    confidential: bool,
}

/// Every issue related to one, lowest number first; never paged, since the
/// tracker caps them.
#[derive(Debug, Serialize)]
pub(in crate::api) struct RelatedIssues {
    items: Vec<RelatedIssue>,
    unreadable: usize,
}

impl From<RelatedIssuesDto> for RelatedIssues {
    fn from(related: RelatedIssuesDto) -> Self {
        RelatedIssues {
            items: related
                .issues
                .into_iter()
                .map(|issue| RelatedIssue {
                    number: issue.number,
                    title: issue.title,
                    status: issue.status.into(),
                    kind: issue.kind,
                    confidential: issue.confidential,
                })
                .collect(),
            unreadable: related.unreadable,
        }
    }
}

/// `GET /_api/v1/repos/{uid}/issues/{number}/related`.
pub(in crate::api) async fn list_related(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
) -> Result<Json<RelatedIssues>, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    let related = tracker_client::related_issues(gate.link, &gate.target.resolved.uid, &gate.viewer, number.get()?)
        .await
        .map_err(|e| tracker_error(&e))?
        .ok_or_else(no_such_issue)?;
    Ok(Json(related.into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RelatedInput {
    #[serde(default)]
    add: Vec<u64>,
    #[serde(default)]
    remove: Vec<u64>,
}

/// `POST /_api/v1/repos/{uid}/issues/{number}/related`: relates the issue to
/// those in `add` and takes the links to those in `remove` away. Answers the
/// issues related to it afterwards; a dry run asks the tracker for the same.
pub(in crate::api) async fn edit_related(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Write).await?;
    let number = number.get()?;
    let (ctx, principal, gate) = (&*ctx, &principal, &gate);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: RelatedInput = parse(&body)?;
            gate.target.require_unarchived()?;
            let request = EditRelatedIssuesRequest {
                actor: gate.actor(principal).to_string(),
                add: input.add,
                remove: input.remove,
                is_moderator: gate.permission >= Permission::Developer,
                dry_run: mode == Mode::DryRun,
            };
            let related = tracker_client::edit_related_issues(
                gate.link,
                &gate.target.resolved.uid,
                &gate.viewer,
                number,
                &request,
            )
            .await
            .map_err(|e| tracker_error(&e))?;
            if mode == Mode::Apply {
                gate.record(ctx, principal, "issue.related", &format!("#{number}"), None)
                    .await;
            }
            Ok(Json(RelatedIssues::from(related)).into_response())
        })
        .await;
    Ok(response)
}
