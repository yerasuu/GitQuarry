use super::{require_manage_permission, resolve_target, tracker_unavailable};
use crate::webui::{
    AppError, State_, effective_locale, markdown, repo_link, require_csrf, require_login, tracker_client, url_encode,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_wire::tracker::EditIssueRequest;

#[derive(serde::Deserialize)]
pub(crate) struct TaskForm {
    repo: String,
    number: u64,
    index: usize,
    /// The issue's version when the box was rendered; the index only means
    /// something against that body.
    #[serde(default)]
    version: String,
    #[serde(default)]
    csrf: String,
}

/// `POST /_issues/task`: flips one task box of the issue's body. Same bar as
/// editing the body (author or `Developer`+), and the same version check, so
/// a toggle made against a body someone has since rewritten is refused
/// instead of landing on whichever task now holds that index.
pub(crate) async fn handler_task_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<TaskForm>,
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
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;
    let Some(issue) = tracker_client::get_issue(tracker, &resolved.uid, &viewer, form.number).await? else {
        return Err(AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::tracker::issue_not_found(locale, form.number)
        )));
    };

    let back = repo_link(&name, "issue", "").number(form.number).to_string();
    let Some(body) = markdown::toggle_task(&issue.body, form.index) else {
        let notice = gitquarry_i18n::web::repo::issues::task_not_found(locale);
        return Err(AppError::flash_back(&headers, &back, anyhow::anyhow!("{notice}")));
    };
    let req = EditIssueRequest {
        actor: me.username.clone(),
        title: issue.title,
        body,
        labels_csv: issue.labels.join(","),
        assignees_csv: issue.assignees.join(","),
        milestone: issue.milestone,
        priority: issue.priority,
        kind: issue.kind,
        parent: None,
        time_estimate: None,
        confidential: None,
        // A hand-rolled POST without a version is still checked against what
        // was read here, so the write cannot land on a body that moved since.
        expected_version: tracker_client::expected_version(form.version).or(issue.version),
    };
    let ok = tracker_client::edit_issue(tracker, &resolved.uid, &viewer, form.number, &req)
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
        "issue.edit",
        &format!("{name}#{}", form.number),
        None,
    )
    .await;
    Ok(Redirect::to(&back).into_response())
}
