//! `/_issues/subtasks*`: hanging a new or an existing issue under the one
//! whose page the form is on. The parent lives in the child, so the child is
//! the only issue either of them writes.

use super::relations::parse_issue_number;
use super::{require_manage_permission, resolve_target, tracker_unavailable};
use crate::webui::{
    AppError, State_, effective_locale, repo_link, require_csrf, require_login, tracker_client, url_encode,
};
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_wire::tracker::{CreateIssueRequest, IssueChangeRequest, IssueFieldChange};

#[derive(serde::Deserialize)]
pub(crate) struct NewSubtaskForm {
    repo: String,
    /// The parent.
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    csrf: String,
}

#[derive(serde::Deserialize)]
pub(crate) struct AddSubtaskForm {
    repo: String,
    /// The parent.
    number: u64,
    /// An issue number, with or without `#`.
    #[serde(default)]
    child: String,
    #[serde(default)]
    csrf: String,
}

/// What tracker found wrong with the form's own values goes back to the page
/// holding it; anything else is [`tracker_client::app_error`]'s.
fn refused(headers: &HeaderMap, to: &str, e: anyhow::Error) -> AppError {
    let invalid = e
        .downcast_ref::<tracker_client::TrackerRefusal>()
        .is_some_and(|refusal| refusal.status == StatusCode::BAD_REQUEST);
    if invalid {
        AppError::flash_back(headers, to, e)
    } else {
        tracker_client::app_error(e)
    }
}

/// Anyone who can see the repo may file an issue, but only who can edit the
/// parent files one under it.
pub(crate) async fn handler_subtask_create_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<NewSubtaskForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_manage_permission(&ctx, &me, &resolved, &name, form.number, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let page = repo_link(&name, "issue", "").number(form.number).to_string();

    let request = CreateIssueRequest {
        priority: None,
        kind: super::fields::submitted(&form.kind).map(str::to_string),
        parent: Some(form.number),
        title: form.title,
        body: String::new(),
        actor: me.username,
    };
    let issue = tracker_client::create_issue(tracker, &resolved.uid, &request)
        .await
        .map_err(|e| refused(&headers, &page, e))?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &request.actor,
        "issue.create",
        &format!("{name}#{}", issue.number),
        Some(format!("parent #{}", form.number)),
    )
    .await;
    Ok(Redirect::to(&format!("{page}#issue-subtasks")).into_response())
}

/// Needs the edit permission on the child, whose parent this replaces, as
/// well as on the parent.
pub(crate) async fn handler_subtask_add_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<AddSubtaskForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_manage_permission(&ctx, &me, &resolved, &name, form.number, locale).await?;
    let child = parse_issue_number(&form.child, locale)?;
    require_manage_permission(&ctx, &me, &resolved, &name, child, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let page = repo_link(&name, "issue", "").number(form.number).to_string();

    let change = IssueChangeRequest {
        actor: me.username,
        change: IssueFieldChange::SetParent(Some(form.number)),
    };
    let ok = tracker_client::change_issue(tracker, &resolved.uid, child, &change)
        .await
        .map_err(|e| refused(&headers, &page, e))?;
    if !ok {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::cas_conflict(locale)
        )));
    }

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &change.actor,
        "issue.edit",
        &format!("{name}#{child}"),
        Some("parent".to_string()),
    )
    .await;
    Ok(Redirect::to(&format!("{page}#issue-subtasks")).into_response())
}
