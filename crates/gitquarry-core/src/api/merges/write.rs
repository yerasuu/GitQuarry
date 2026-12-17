use super::read::{AnchorBody, CommentBody, ReviewBody};
use super::{Access, Gate, MrBody, Verdict, domain_error, edit_conflict, invalid, no_such_mr, number};
use crate::api::auth::{ApiPrincipal, Area};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::target;
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::domain::merge_request::{self as mrs, StateChange};
use crate::storage::Cas;
use crate::storage::audit;
use crate::storage::merge_requests::{CommentAnchor, DiffSide, MergeRequestMeta};
use crate::validate;
use axum::Json;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use gitquarry_i18n::Locale;
use serde::Deserialize;
use std::sync::Arc;

async fn record(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    action: &str,
    gate: &Gate,
    number: u64,
    detail: Option<String>,
) {
    audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &principal.user().username,
        action,
        &format!("{}#{number}", gate.target.full_name),
        detail,
    )
    .await;
}

fn text(field: &str, value: &str) -> Result<(), ApiError> {
    validate::validate_text_body(value).map_err(|e| invalid(field, &e))
}

fn branch(field: &str, value: &str) -> Result<(), ApiError> {
    validate::validate_rev(value).map_err(|e| invalid(field, &e))
}

/// The merge request `number`, `not_found` if the repo has none.
async fn existing(ctx: &AppContext, gate: &Gate, number: u64) -> Result<MergeRequestMeta, ApiError> {
    mrs::get(ctx, &gate.target.resolved, number)
        .await
        .map_err(|e| ApiError::internal(&e))?
        .ok_or_else(|| no_such_mr(number))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    /// A fork of this repo the source branch lives on, as `namespace/name`;
    /// this repo when absent. The token must be able to read it.
    source_repo: Option<String>,
    source_branch: String,
    target_branch: String,
    /// The source tip's subject when absent or blank.
    title: Option<String>,
    /// The source tip's body when absent or blank.
    description: Option<String>,
}

/// `POST /_api/v1/merges/create/{namespace/name}`: opens a merge request
/// from `source_branch` (of this repo, or of a fork of it named by
/// `source_repo`) into `target_branch`, as the web UI's new-merge-request
/// form does. Answers `201` with the merge request and its view URL in
/// `Location`.
pub(in crate::api) async fn create(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, path, Access::Write).await?;
    let (ctx, principal, gate) = (&ctx, &principal, &gate);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let body: CreateBody = parse(&body)?;
            branch("source_branch", &body.source_branch)?;
            branch("target_branch", &body.target_branch)?;
            let title = body.title.as_deref().unwrap_or_default().trim();
            if !title.is_empty() {
                validate::validate_issue_title(title).map_err(|e| invalid("title", &e))?;
            }
            let description = body.description.as_deref().unwrap_or_default();
            text("description", description)?;
            let resolved = &gate.target.resolved;
            let source_uid = match body.source_repo.as_deref() {
                None | Some("") => resolved.uid.clone(),
                Some(name) => {
                    let source = target(ctx, Ok(Path(name.to_string()))).await?;
                    principal
                        .require(
                            ctx,
                            Area::Repo,
                            &source.resolved.uid,
                            &source.full_name,
                            Permission::Reporter,
                        )
                        .await?;
                    source.resolved.uid
                }
            };
            let new = mrs::NewMergeRequest {
                source_repo: &source_uid,
                source_branch: &body.source_branch,
                target_branch: &body.target_branch,
                title,
                description,
                author: &principal.user().username,
            };
            if mode == Mode::DryRun {
                let mr = mrs::preview_create(ctx, resolved, &new, Locale::DEFAULT)
                    .await
                    .map_err(|e| domain_error(&e))?;
                return Ok(Json(MrBody::from(mr)).into_response());
            }
            let mr = mrs::create(ctx, resolved, new, Locale::DEFAULT)
                .await
                .map_err(|e| domain_error(&e))?;
            record(ctx, principal, "merge_request.create", gate, mr.number, None).await;
            let location = format!(
                "{}/merges/view/{}?number={}",
                crate::api::PREFIX,
                gate.target.full_name,
                mr.number
            );
            Ok((
                StatusCode::CREATED,
                [(header::LOCATION, location)],
                Json(MrBody::from(mr)),
            )
                .into_response())
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnchorInput {
    path: String,
    /// `new` when absent: a context line anchors on the new side.
    #[serde(default)]
    side: Side,
    line: u32,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Side {
    Old,
    #[default]
    New,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommentInput {
    body: String,
    /// A diff line to hang the comment off; the thread when absent.
    anchor: Option<AnchorInput>,
}

/// `POST /_api/v1/merges/comment/{namespace/name}?number=`: adds a comment
/// to the thread, or to one diff line with `anchor`. Answers `201` with
/// the comment.
pub(in crate::api) async fn comment(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let number = number(&uri)?;
    let gate = Gate::open(&ctx, &principal, path, Access::Write).await?;
    let (ctx, principal, gate) = (&ctx, &principal, &gate);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: CommentInput = parse(&body)?;
            let body = input.body.trim();
            if body.is_empty() {
                return Err(ApiError::new(ErrorCode::InvalidParameter, "`body` must not be empty"));
            }
            text("body", body)?;
            let anchor = input
                .anchor
                .map(|a| {
                    validate::validate_tree_path(&a.path).map_err(|e| invalid("anchor.path", &e))?;
                    if a.path.is_empty() || a.line == 0 {
                        return Err(ApiError::new(
                            ErrorCode::InvalidParameter,
                            "`anchor` needs a file path and a line from 1",
                        ));
                    }
                    Ok(CommentAnchor {
                        path: a.path,
                        side: match a.side {
                            Side::Old => DiffSide::Old,
                            Side::New => DiffSide::New,
                        },
                        line: a.line,
                    })
                })
                .transpose()?;
            let comment = CommentBody {
                id: None,
                author: principal.user().username.clone(),
                body: body.to_string(),
                created_at: gitquarry_wire::time::now_stamp(),
                anchor: anchor.as_ref().map(AnchorBody::from),
            };
            let resolved = &gate.target.resolved;
            if mode == Mode::DryRun {
                existing(ctx, gate, number).await?;
            } else {
                let author = comment.author.as_str();
                match anchor {
                    Some(anchor) => {
                        mrs::add_line_comment(ctx, resolved, number, author, body, anchor, Locale::DEFAULT).await
                    }
                    None => mrs::add_comment(ctx, resolved, number, author, body, Locale::DEFAULT).await,
                }
                .map_err(|e| domain_error(&e))?;
                record(ctx, principal, "merge_request.comment", gate, number, None).await;
            }
            let status = if mode == Mode::DryRun {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            Ok((status, Json(comment)).into_response())
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewInput {
    verdict: Verdict,
    #[serde(default)]
    body: String,
    /// The source head the review is of, as the view answered it: a review
    /// of any other head is refused with `stale_head`. `null` only for a
    /// merge request whose source branch is gone.
    head_sha: Option<String>,
}

/// `POST /_api/v1/merges/review/{namespace/name}?number=`: records a
/// review bound to `head_sha`. Answers `201` with the review.
pub(in crate::api) async fn review(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let number = number(&uri)?;
    let gate = Gate::open(&ctx, &principal, path, Access::Write).await?;
    let (ctx, principal, gate) = (&ctx, &principal, &gate);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: ReviewInput = parse(&body)?;
            let body = input.body.trim();
            text("body", body)?;
            if let Some(sha) = input.head_sha.as_deref() {
                validate::validate_sha(sha).map_err(|e| invalid("head_sha", &e))?;
            }
            let new = mrs::NewReview {
                author: &principal.user().username,
                verdict: input.verdict.into(),
                body,
                seen_head: input.head_sha.as_deref(),
            };
            let resolved = &gate.target.resolved;
            let review = mrs::preview_review(ctx, resolved, number, &new, Locale::DEFAULT)
                .await
                .map_err(|e| domain_error(&e))?;
            let status = if mode == Mode::DryRun {
                StatusCode::OK
            } else {
                mrs::add_review(ctx, resolved, number, new, Locale::DEFAULT)
                    .await
                    .map_err(|e| domain_error(&e))?;
                record(ctx, principal, "merge_request.review", gate, number, None).await;
                StatusCode::CREATED
            };
            let body = ReviewBody {
                author: review.author,
                verdict: review.verdict.into(),
                body: review.body,
                created_at: review.created_at,
                current: review.head_sha.is_some(),
                head_sha: review.head_sha,
            };
            Ok((status, Json(body)).into_response())
        })
        .await;
    Ok(response)
}

/// Gates an action on an existing merge request that its author may take
/// and anyone else needs `Developer` for, as `mrs::may_manage` decides.
async fn manageable(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    gate: &Gate,
    number: u64,
) -> Result<MergeRequestMeta, ApiError> {
    let mr = existing(ctx, gate, number).await?;
    if mrs::may_manage(&mr.author, &principal.user().username, Some(gate.permission)) {
        Ok(mr)
    } else {
        Err(ApiError::new(
            ErrorCode::Forbidden,
            "only the merge request's author or a developer of the repo may do that",
        )
        .with_hint("the token's scopes, its ceiling on the repo, or its owner's permission are too low"))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditInput {
    title: Option<String>,
    /// `""` clears it.
    description: Option<String>,
    /// Each one of the repo's labels. The whole list: `[]` clears it.
    labels: Option<Vec<String>>,
    /// Usernames. The whole list: `[]` clears it.
    assignees: Option<Vec<String>>,
    /// Usernames asked to review. The whole list: `[]` clears it.
    reviewers: Option<Vec<String>>,
}

/// `names` as the comma-separated field `mrs::MrMetadataEdit` takes, each
/// checked to be one name.
fn csv(field: &str, names: Option<Vec<String>>, current: &[String]) -> Result<String, ApiError> {
    let Some(names) = names else {
        return Ok(current.join(","));
    };
    if let Some(bad) = names
        .iter()
        .find(|n| n.trim().is_empty() || n.contains(',') || n.chars().any(char::is_control))
    {
        return Err(ApiError::new(
            ErrorCode::InvalidParameter,
            format!("`{field}`: `{bad}` is not a name"),
        ));
    }
    Ok(names.join(","))
}

/// `PATCH /_api/v1/merges/edit/{namespace/name}?number=`: the fields given,
/// the rest left as they are, as the web UI's edit form saves them.
pub(in crate::api) async fn edit(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let number = number(&uri)?;
    let gate = Gate::open(&ctx, &principal, path, Access::Write).await?;
    let (ctx, principal, gate) = (&ctx, &principal, &gate);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: EditInput = parse(&body)?;
            let current = manageable(ctx, principal, gate, number).await?;
            let title = input.title.unwrap_or(current.title);
            validate::validate_issue_title(&title).map_err(|e| invalid("title", &e))?;
            let description = input.description.unwrap_or(current.description);
            text("description", &description)?;
            let labels = csv("labels", input.labels, &current.labels)?;
            let assignees = csv("assignees", input.assignees, &current.assignees)?;
            let reviewers = csv("reviewers", input.reviewers, &current.requested_reviewers)?;
            let edit = mrs::MrMetadataEdit {
                title: &title,
                description: &description,
                labels_csv: &labels,
                assignees_csv: &assignees,
                reviewers_csv: &reviewers,
                milestone: current.milestone,
            };
            let resolved = &gate.target.resolved;
            let preview = mrs::preview_edit(ctx, resolved, number, &edit, Locale::DEFAULT)
                .await
                .map_err(|e| domain_error(&e))?;
            if mode == Mode::Apply {
                match mrs::edit_metadata(ctx, resolved, number, edit, Locale::DEFAULT)
                    .await
                    .map_err(|e| domain_error(&e))?
                {
                    Cas::Ok => record(ctx, principal, "merge_request.edit_metadata", gate, number, None).await,
                    Cas::Conflict => return Err(edit_conflict()),
                }
            }
            Ok(Json(MrBody::from(preview)).into_response())
        })
        .await;
    Ok(response)
}

/// The body of an action that takes none: empty or `{}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoFields {}

/// Applies `change` to `?number=`, for the four routes below.
async fn change_state(
    ctx: Arc<AppContext>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    uri: &Uri,
    write: WriteRequest,
    change: StateChange,
) -> Result<Response, ApiError> {
    let number = number(uri)?;
    let gate = Gate::open(&ctx, &principal, path, Access::Write).await?;
    let (ctx, principal, gate) = (&ctx, &principal, &gate);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            let mut mr = manageable(ctx, principal, gate, number).await?;
            change.apply(&mut mr, Locale::DEFAULT).map_err(|e| domain_error(&e))?;
            if mode == Mode::Apply {
                match mrs::change_state(ctx, &gate.target.resolved, number, change, Locale::DEFAULT)
                    .await
                    .map_err(|e| domain_error(&e))?
                {
                    Cas::Ok => {
                        let action = match change {
                            StateChange::Close => "merge_request.close",
                            StateChange::Reopen => "merge_request.reopen",
                            StateChange::MarkDraft => "merge_request.mark_draft",
                            StateChange::MarkReady => "merge_request.mark_ready",
                        };
                        record(ctx, principal, action, gate, number, None).await;
                    }
                    Cas::Conflict => return Err(edit_conflict()),
                }
            }
            Ok(Json(MrBody::from(mr)).into_response())
        })
        .await;
    Ok(response)
}

/// `POST /_api/v1/merges/close/{namespace/name}?number=`: an open merge
/// request, draft or not, to closed.
pub(in crate::api) async fn close(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    change_state(ctx, principal, path, &uri, write, StateChange::Close).await
}

/// `POST /_api/v1/merges/reopen/{namespace/name}?number=`: a closed merge
/// request back to open; a merged one never reopens.
pub(in crate::api) async fn reopen(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    change_state(ctx, principal, path, &uri, write, StateChange::Reopen).await
}

/// `POST /_api/v1/merges/ready/{namespace/name}?number=`: an open draft to
/// ready for merging.
pub(in crate::api) async fn ready(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    change_state(ctx, principal, path, &uri, write, StateChange::MarkReady).await
}

/// `POST /_api/v1/merges/draft/{namespace/name}?number=`: an open merge
/// request back to draft, which can't be merged.
pub(in crate::api) async fn draft(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    change_state(ctx, principal, path, &uri, write, StateChange::MarkDraft).await
}
