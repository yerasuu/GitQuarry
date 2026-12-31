use super::{is_developer, resolve_target, tracker_unavailable};
use crate::validate::require_comment;
use crate::webui::{
    AppError, State_, effective_locale, repo_link, require_csrf, require_login, tracker_client, url_encode,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::validate::{normalize_newlines, trim_blank_lines};
use gitquarry_wire::tracker::EditIssueCommentRequest;

#[derive(serde::Deserialize)]
pub(crate) struct IssueCommentForm {
    repo: String,
    number: u64,
    #[serde(default)]
    body: String,
    #[serde(default)]
    csrf: String,
}

/// No permission check beyond login, same bar as [`resolve_target`]'s own
/// doc comment on `create`; on a locked issue tracker also wants `me` to be
/// `Developer`+, which is resolved here and passed along.
pub(crate) async fn handler_comment_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<IssueCommentForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;

    let body = normalize_newlines(&form.body);
    let back = repo_link(&name, "issue", "").number(form.number).to_string();
    let body = trim_blank_lines(&body);
    require_comment(body, locale).map_err(|e| AppError::flash_back(&headers, &back, e))?;

    let is_moderator = is_developer(&ctx, &me, &name).await?;
    tracker_client::add_issue_comment(
        tracker,
        &resolved.uid,
        &viewer,
        form.number,
        &me.username,
        body,
        is_moderator,
    )
    .await
    .map_err(tracker_client::app_error)?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "issue.comment",
        &format!("{name}#{}", form.number),
        None,
    )
    .await;
    Ok(Redirect::to(&back).into_response())
}

#[derive(serde::Deserialize)]
pub(crate) struct EditIssueCommentForm {
    repo: String,
    number: u64,
    comment_id: String,
    #[serde(default)]
    body: String,
    /// The comment's version when the form was rendered.
    #[serde(default)]
    version: String,
    #[serde(default)]
    csrf: String,
}

/// No permission check beyond login here — tracker's own `edit_comment`
/// itself bails unless `me` is the comment's own author, same
/// author-only bar `i18n::shared::not_comment_author` describes, no
/// `Developer`+ override. `Developer`+ only matters on a locked issue, where
/// tracker refuses the edit to anyone below it.
pub(crate) async fn handler_comment_edit_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<EditIssueCommentForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    crate::validate::validate_comment_id(&form.comment_id).map_err(AppError::bad_request)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;

    let body = normalize_newlines(&form.body);
    let back = repo_link(&name, "issue", "").number(form.number).to_string();
    let body = trim_blank_lines(&body);
    require_comment(body, locale).map_err(|e| AppError::flash_back(&headers, &back, e))?;

    let req = EditIssueCommentRequest {
        actor: me.username.clone(),
        body: body.to_string(),
        expected_version: tracker_client::expected_version(form.version),
        is_moderator: is_developer(&ctx, &me, &name).await?,
    };
    let ok = tracker_client::edit_issue_comment(tracker, &resolved.uid, &viewer, form.number, &form.comment_id, &req)
        .await
        .map_err(|e| tracker_client::edit_error(&headers, &back, locale, e))?;
    if !ok {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::cas_conflict(locale)
        )));
    }

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "issue.comment.edit",
        &format!("{name}#{}", form.number),
        None,
    )
    .await;
    Ok(Redirect::to(&back).into_response())
}

#[derive(serde::Deserialize)]
pub(crate) struct DeleteIssueCommentForm {
    repo: String,
    number: u64,
    comment_id: String,
    #[serde(default)]
    csrf: String,
}

/// Author-only, unless `me` is `Developer`+ on the repo — same moderation
/// override tracker's `delete_comment`'s `is_moderator` param grants (see
/// [`handler_comment_edit_post`], which stays strictly author-only).
pub(crate) async fn handler_comment_delete_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<DeleteIssueCommentForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    crate::validate::validate_comment_id(&form.comment_id).map_err(AppError::bad_request)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;
    let is_moderator = is_developer(&ctx, &me, &name).await?;

    tracker_client::delete_issue_comment(
        tracker,
        &resolved.uid,
        &viewer,
        form.number,
        &form.comment_id,
        &me.username,
        is_moderator,
    )
    .await
    .map_err(tracker_client::app_error)?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "issue.comment.delete",
        &format!("{name}#{}", form.number),
        None,
    )
    .await;
    Ok(Redirect::to(&repo_link(&name, "issue", "").number(form.number).to_string()).into_response())
}
