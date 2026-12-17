use super::{Access, Gate, MrBody, Strategy, domain_error, no_such_mr, number};
use crate::api::auth::ApiPrincipal;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::domain::merge_request::{self as mrs, MergeOutcome, MergePreview};
use crate::storage::audit;
use axum::Json;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::Uri;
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
    merge_request: MrBody,
}

fn conflict(paths: &[String]) -> ApiError {
    ApiError::new(
        ErrorCode::MergeConflict,
        format!("the merge conflicts in: {}", paths.join(", ")),
    )
    .with_hint("merge the target branch into the source and resolve the conflicts, then push and retry")
}

/// `POST /_api/v1/merges/merge/{namespace/name}?number=`: lands the merge
/// request on its target branch with `strategy` (`merge`, `squash`,
/// `rebase` or `fast_forward`), through the same gates as the web UI's
/// merge button. Needs `Developer` from the owner and the token both, the
/// author included. A conflict is `merge_conflict` with nothing written; a
/// dry run runs every gate and the conflict probe and lands nothing.
pub(in crate::api) async fn merge(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let number = number(&uri)?;
    let gate = Gate::open(&ctx, &principal, path, Access::Write).await?;
    if !mrs::may_merge(Some(gate.permission)) {
        return Err(
            ApiError::new(ErrorCode::Forbidden, "merging needs developer on this repo")
                .with_hint("the token's scopes, its ceiling on the repo, or its owner's permission are too low"),
        );
    }
    let (ctx, principal, gate) = (&ctx, &principal, &gate);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: MergeInput = parse(&body)?;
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
                    ctx.backend().as_ref(),
                    &ctx.cipher,
                    username,
                    "merge_request.merge",
                    &format!("{}#{number}", gate.target.full_name),
                    Some(sha.clone()),
                )
                .await;
                (Some(sha), None, deleted)
            };
            let mr = mrs::get(ctx, resolved, number)
                .await
                .map_err(|e| ApiError::internal(&e))?
                .ok_or_else(|| no_such_mr(number))?;
            Ok(Json(MergeBody {
                merge_commit_sha,
                head_sha,
                source_branch_deleted: deleted,
                merge_request: MrBody::from(mr),
            })
            .into_response())
        })
        .await;
    Ok(response)
}
