use super::{Access, Gate, MrNumber, no_such_mr};
use crate::api::auth::ApiPrincipal;
use crate::api::code::{self, DiffBody};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::RepoUid;
use crate::app::AppContext;
use crate::domain::merge_request::{self as mrs, Compared};
use axum::Json;
use axum::extract::State;
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::sync::Arc;

#[derive(Debug, Serialize)]
struct MergeRequestDiff {
    /// The source's head or, once merged, the commit that landed.
    revision: String,
    #[serde(flatten)]
    diff: DiffBody,
}

/// `GET /_api/v1/repos/{uid}/merges/{number}/diff[?path=]`: what the merge
/// request changes, from the merge base of its branches to the source's head,
/// which for a fork is not in the repo's own history. In the shape and under
/// the caps of the repo's own diff.
pub(in crate::api) async fn diff(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: MrNumber,
    uri: Uri,
) -> Result<Response, ApiError> {
    let path = form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        .filter(|(key, _)| key == "path")
        .last()
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default();
    let gate = Gate::open(&ctx, &principal, uid, Access::Read).await?;
    let target = &gate.target.resolved;
    principal.require_path(&ctx, &target.uid, &path).await?;
    let internal = |e: anyhow::Error| ApiError::internal(&e);
    let mr = mrs::get(&ctx, target, number.get()?)
        .await
        .map_err(internal)?
        .ok_or_else(no_such_mr)?;
    let mirror = ctx.open_mirror_read(target).await.map_err(internal)?;
    let (base, revision) = match mrs::compared(&ctx, target, &mirror.path, &mr).await.map_err(internal)? {
        Compared::Commits { base, head } => (base, head),
        Compared::Unrelated => {
            return Err(ApiError::new(
                ErrorCode::NotFound,
                "the source and target branches have no commit in common, so there is no base to compare from",
            )
            .with_hint("rebase the source branch onto the target"));
        }
        Compared::Gone => {
            return Err(ApiError::new(
                ErrorCode::NotFound,
                "the source branch or its fork is gone and nothing was merged, so there is no diff",
            )
            .with_hint("view the merge request: its `head_sha` is `null` while the source is gone"));
        }
    };
    let diff = code::compare(&ctx, &mirror.path, base, &revision, &path).await?;
    Ok(Json(MergeRequestDiff { revision, diff }).into_response())
}
