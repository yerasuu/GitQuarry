use super::write::unchanged;
use super::{Access, Gate, MrBody, MrNumber, Strategy, domain_error, no_such_mr};
use crate::api::audit;
use crate::api::auth::ApiPrincipal;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::RepoUid;
use crate::api::resource::{IfMatch, Resource};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::domain::merge_request::{self as mrs, MergeOutcome, MergePreview};
use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use gitquarry_i18n::Locale;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MergeInput {
    /// `merge` when absent.
    #[serde(default)]
    strategy: Strategy,
    /// Deletes a same-repo source branch once merged, unless it is
    /// protected or the default branch; a fork's is never touched.
    #[serde(default)]
    delete_source_branch: bool,
}

#[derive(Serialize)]
struct MergeBody {
    /// The commit the target branch now points at; in a dry run, `null`.
    merge_commit_sha: Option<String>,
    /// In a dry run, the source commit that would land; `null` otherwise.
    head_sha: Option<String>,
    source_branch_deleted: bool,
    merge_request: Resource<MrBody>,
}

fn conflict(paths: &[String]) -> ApiError {
    ApiError::new(
        ErrorCode::MergeConflict,
        format!("the merge conflicts in: {}", paths.join(", ")),
    )
    .with_hint("merge the target branch into the source and resolve the conflicts, then push and retry")
}

/// `POST /_api/v1/repos/{uid}/merges/{number}/merge`: lands the merge
/// request on its target branch with `strategy` (`merge`, `squash`,
/// `rebase` or `fast_forward`), through the same gates as the web UI's
/// merge button. Needs `repo:merge` or `repo:admin`, and `Developer` from
/// the owner and the token both, the author included. A conflict is
/// `merge_conflict` with nothing written; a dry run runs every gate and the
/// conflict probe and lands nothing. With `If-Match`, only while the merge request still answers that `ETag`, which
/// covers its source head; without, the head current when the merge runs
/// lands.
pub(in crate::api) async fn merge(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: MrNumber,
    if_match: IfMatch,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Access::Merge).await?;
    let number = number.get()?;
    if !gate.can_merge(&ctx, &principal).await?
        || !mrs::may_merge_now(&ctx, principal.user(), &gate.target.full_name)
            .await
            .map_err(|e| ApiError::internal(&e))?
    {
        return Err(
            ApiError::new(ErrorCode::Forbidden, "merging needs developer on this repo")
                .with_hint("the token's owner has a lower permission there"),
        );
    }
    let (ctx, principal, gate, headers) = (&ctx, &principal, &gate, &headers);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: MergeInput = parse(&body)?;
            unchanged(ctx, principal, gate, number, headers, &if_match).await?;
            let resolved = &gate.target.resolved;
            let username = principal.user().username.as_str();
            let (merge_commit_sha, head_sha, deleted) = if mode == Mode::DryRun {
                match mrs::preview_merge(ctx, resolved, number, &input.strategy.into(), Locale::DEFAULT)
                    .await
                    .map_err(|e| domain_error(&e))?
                {
                    MergePreview::Conflict(paths) => return Err(conflict(&paths)),
                    MergePreview::Clean { head_sha, .. } => (None, Some(head_sha), false),
                }
            } else {
                let (outcome, deleted) = mrs::merge_and_delete_source(
                    ctx,
                    resolved,
                    number,
                    username,
                    input.strategy.into(),
                    input.delete_source_branch,
                    Locale::DEFAULT,
                )
                .await
                .map_err(|e| domain_error(&e))?;
                let sha = match outcome {
                    MergeOutcome::Conflict(paths) => return Err(conflict(&paths)),
                    MergeOutcome::Merged(sha) => sha,
                };
                audit::record(
                    ctx,
                    principal,
                    "merge_request.merge",
                    &resolved.uid,
                    &format!("{}!{number}", gate.target.full_name),
                    Some(sha.clone()),
                )
                .await;
                (Some(sha), None, deleted)
            };
            let mr = mrs::get(ctx, resolved, number)
                .await
                .map_err(|e| ApiError::internal(&e))?
                .ok_or_else(no_such_mr)?;
            Ok(Json(MergeBody {
                merge_commit_sha,
                head_sha,
                source_branch_deleted: deleted,
                merge_request: gate.resource(headers, mr),
            })
            .into_response())
        })
        .await;
    Ok(response)
}
