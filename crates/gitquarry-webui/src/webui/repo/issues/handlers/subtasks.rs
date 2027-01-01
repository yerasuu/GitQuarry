//! `/_issues/subtasks*`: hanging a new or an existing issue under the one
//! whose page the form is on. The parent lives in the child, so the child is
//! the only issue either of them writes.

use super::create::created_detail;
use super::relations::parse_issue_number;
use super::{refused, require_manage_permission, resolve_target, tracker_unavailable};
use crate::webui::{
    AppError, State_, effective_locale, repo_link, require_csrf, require_login, tracker_client, url_encode,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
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
    confidential: Option<String>,
    /// Whether the form offered the box above, which it does under a
    /// confidential parent.
    confidential_offered: Option<String>,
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
    let parent = require_manage_permission(&ctx, &me, &resolved, &name, form.number, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;
    let page = repo_link(&name, "issue", "").number(form.number).to_string();

    let request = CreateIssueRequest {
        priority: None,
        kind: super::fields::submitted(&form.kind).map(str::to_string),
        parent: Some(form.number),
        title: form.title,
        body: String::new(),
        actor: me.username,
        actor_uid: Some(me.uid),
        // The parent may have been marked since the form was opened.
        confidential: form.confidential.is_some() || (parent.confidential && form.confidential_offered.is_none()),
        ..CreateIssueRequest::default()
    };
    let send = || tracker_client::create_issue(tracker, &resolved.uid, &viewer, &request);
    let issue = tracker_client::admitting_confidential(&ctx, send)
        .await
        .map_err(|e| refused(&headers, &page, e).keeping(&headers, &[("title", &request.title)]))?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &request.actor,
        "issue.create",
        &format!("{name}#{}", issue.number),
        created_detail(&request),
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
    let page = repo_link(&name, "issue", "").number(form.number).to_string();
    let back = |e: AppError| {
        e.sent_back(&headers, &page)
            .keeping(&headers, &[("child", &form.child)])
    };
    let child = parse_issue_number(&form.child, locale).map_err(back)?;
    require_manage_permission(&ctx, &me, &resolved, &name, child, locale)
        .await
        .map_err(back)?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;

    let change = IssueChangeRequest {
        actor: me.username,
        change: IssueFieldChange::SetParent(Some(form.number)),
        confirmed_version: None,
    };
    let ok = tracker_client::change_issue(tracker, &resolved.uid, &viewer, child, &change)
        .await
        .map_err(|e| refused(&headers, &page, e).keeping(&headers, &[("child", &form.child)]))?;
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
