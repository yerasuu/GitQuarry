use super::{
    CommentBody, CommentId, IssueNumber, NoFields, Writer, answer, edit_conflict, expected_version, invalid,
    no_such_comment, no_such_issue,
};
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::{self, Page, PageRequest, PartialPage};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::RepoUid;
use crate::api::resource::{IfMatch, Operation};
use crate::api::tracker::{Gate, tracker_error};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::tracker_client;
use crate::validate;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use gitquarry_wire::tracker::{EditIssueCommentRequest, IssueCommentDto};
use serde::Deserialize;
use std::sync::Arc;

/// `GET /_api/v1/repos/{uid}/issues/{number}/comments`: one page of the
/// issue's comments, oldest first. One that can't be parsed is counted in
/// `unreadable`.
pub(in crate::api) async fn list_comments(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    page: PageRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    let number = number.get()?;
    let repo_uid = &gate.target.resolved.uid;
    let scope = format!("issues.comments:{}:{repo_uid}:{number}", principal.token().uid);
    let skip = page
        .position(&ctx.cipher, &scope)?
        .map(|p| {
            p.parse::<usize>().map_err(|_| {
                ApiError::new(ErrorCode::InvalidCursor, "the cursor is not valid for this listing")
                    .with_hint("pass back `next_cursor` from the previous page unchanged")
            })
        })
        .transpose()?
        .unwrap_or(0);
    let listed = tracker_client::list_issue_comments(gate.link, repo_uid, &gate.viewer, number)
        .await
        .map_err(|e| tracker_error(&e))?
        .ok_or_else(no_such_issue)?;
    let comments = listed.items;
    let total = comments.len();
    let end = skip.saturating_add(page.limit()).min(total);
    let items: Vec<CommentBody> = comments
        .into_iter()
        .skip(skip)
        .take(page.limit())
        .map(CommentBody::from)
        .collect();
    let next_cursor = (end < total)
        .then(|| cursor::seal(&ctx.cipher, &scope, &end.to_string()))
        .transpose()?;
    Ok(Json(PartialPage {
        page: Page { items, next_cursor },
        unreadable: listed.unreadable,
    })
    .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CommentInput {
    body: String,
}

/// The body of a comment without its blank edges: not empty, at most 64 KiB.
fn comment_text(input: &CommentInput) -> Result<&str, ApiError> {
    let body = validate::trim_blank_lines(&input.body);
    if body.is_empty() {
        return Err(ApiError::new(ErrorCode::InvalidParameter, "`body` must not be empty"));
    }
    validate::validate_text_body(body).map_err(|e| invalid("body", &e))?;
    Ok(body)
}

/// Comment `id` on issue `number` as stored now. When it isn't among the ones
/// that can be read it only counts as missing if all of them can: otherwise
/// it may be a damaged one, which the write itself would fail on too.
async fn stored(gate: &Gate<'_>, number: u64, id: &str) -> Result<IssueCommentDto, ApiError> {
    let listed = tracker_client::list_issue_comments(gate.link, &gate.target.resolved.uid, &gate.viewer, number)
        .await
        .map_err(|e| tracker_error(&e))?
        .ok_or_else(no_such_issue)?;
    match listed.items.into_iter().find(|comment| comment.id == id) {
        Some(comment) => Ok(comment),
        None if listed.unreadable > 0 => Err(tracker_error(&anyhow::anyhow!(
            "comment {id} of issue {number} is missing or damaged"
        ))),
        None => Err(no_such_comment()),
    }
}

fn not_the_author() -> ApiError {
    ApiError::new(ErrorCode::Forbidden, "only the comment's author may do that")
        .with_hint("a developer of the repo may delete someone else's comment, never edit it")
}

/// `POST /_api/v1/repos/{uid}/issues/{number}/comments`: comments on the
/// issue as the token's owner. Answers `201` with the comment as stored, and
/// its version as `ETag`.
pub(in crate::api) async fn add_comment(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    headers: HeaderMap,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Write).await?;
    let number = number.get()?;
    let w = Writer {
        ctx: &ctx,
        principal: &principal,
        gate: &gate,
        headers: &headers,
    };
    let response = write
        .run(w.ctx, w.principal, |mode, body| async move {
            let input = parse(&body)?;
            w.gate.target.require_unarchived()?;
            comment(w, mode, number, input).await
        })
        .await;
    Ok(response)
}

pub(super) async fn comment(w: Writer<'_>, mode: Mode, number: u64, input: CommentInput) -> Result<Response, ApiError> {
    let Writer {
        ctx, principal, gate, ..
    } = w;
    let body = comment_text(&input)?;
    let actor = gate.actor(principal);
    if mode == Mode::DryRun {
        gate.existing(number).await?;
        let comment = CommentBody {
            id: None,
            author: actor.to_string(),
            body: body.to_string(),
            created_at: gitquarry_wire::time::now_stamp(),
            etag: None,
        };
        return Ok(Json(comment).into_response());
    }
    let is_moderator = gate.permission >= Permission::Developer;
    let comment = tracker_client::add_issue_comment(
        gate.link,
        &gate.target.resolved.uid,
        &gate.viewer,
        number,
        principal.user(),
        body,
        is_moderator,
    )
    .await
    .map_err(|e| tracker_error(&e))?;
    gate.record(ctx, principal, "issue.comment", &format!("#{number}"), None)
        .await;
    let version = comment.version.clone();
    answer(StatusCode::CREATED, &CommentBody::from(comment), version.as_deref())
}

/// `PATCH /_api/v1/repos/{uid}/issues/{number}/comments/{comment_id}`:
/// replaces the comment's body, which only its author may do; with
/// `If-Match`, only while it is the version that tag names.
pub(in crate::api) async fn edit_comment(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    id: CommentId,
    if_match: IfMatch,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Write).await?;
    let number = number.get()?;
    let id = id.get()?;
    let (ctx, principal, gate, id) = (&ctx, &principal, &gate, &id);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: CommentInput = parse(&body)?;
            gate.target.require_unarchived()?;
            let body = comment_text(&input)?;
            let sent = expected_version(if_match.sent())?;
            let actor = gate.actor(principal);
            let is_moderator = gate.permission >= Permission::Developer;
            if mode == Mode::DryRun {
                let mut comment = stored(gate, number, id).await?;
                if !comment.signature().is_of(&principal.user().account()) {
                    return Err(not_the_author());
                }
                if sent.is_some() && comment.version.is_some() && sent != comment.version {
                    return Err(edit_conflict());
                }
                comment.body = body.to_string();
                comment.version = None;
                return Ok(Json(CommentBody::from(comment)).into_response());
            }
            let req = EditIssueCommentRequest {
                actor: actor.to_string(),
                actor_uid: Some(principal.user().uid.clone()),
                body: body.to_string(),
                expected_version: sent,
                is_moderator,
            };
            let written = tracker_client::edit_issue_comment(
                gate.link,
                &gate.target.resolved.uid,
                &gate.viewer,
                number,
                id,
                &req,
            )
            .await
            .map_err(|e| tracker_error(&e))?;
            if !written {
                return Err(edit_conflict());
            }
            gate.record(ctx, principal, "issue.comment.edit", &format!("#{number}"), None)
                .await;
            let mut comment = stored(gate, number, id).await?;
            let version = comment.version.take();
            answer(StatusCode::OK, &CommentBody::from(comment), version.as_deref())
        })
        .await;
    Ok(response)
}

/// `DELETE /_api/v1/repos/{uid}/issues/{number}/comments/{comment_id}`:
/// its author's, or anyone's for a developer of the repo, as the web UI
/// lets a moderator. Answers the comment as it was.
pub(in crate::api) async fn delete_comment(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    id: CommentId,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Write).await?;
    let number = number.get()?;
    let id = id.get()?;
    let (ctx, principal, gate, id) = (&ctx, &principal, &gate, &id);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            parse::<NoFields>(&body)?;
            gate.target.require_unarchived()?;
            let is_moderator = gate.permission >= Permission::Developer;
            let comment = stored(gate, number, id).await?;
            if mode == Mode::DryRun {
                if !is_moderator && !comment.signature().is_of(&principal.user().account()) {
                    return Err(not_the_author());
                }
            } else {
                tracker_client::delete_issue_comment(
                    gate.link,
                    &gate.target.resolved.uid,
                    &gate.viewer,
                    number,
                    id,
                    principal.user(),
                    is_moderator,
                )
                .await
                .map_err(|e| tracker_error(&e))?;
                gate.record(ctx, principal, "issue.comment.delete", &format!("#{number}"), None)
                    .await;
            }
            Ok(Json(CommentBody::from(comment)).into_response())
        })
        .await;
    Ok(response)
}
