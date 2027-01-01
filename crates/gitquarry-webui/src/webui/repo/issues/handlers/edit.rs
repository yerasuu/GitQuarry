use super::{require_manage_permission, resolve_target, tracker_unavailable};
use crate::webui::{
    AppError, State_, effective_locale, repo_link, require_csrf, require_login, tracker_client, url_encode,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::validate::normalize_newlines;
use gitquarry_wire::tracker::EditIssueRequest;

#[derive(serde::Deserialize)]
pub(crate) struct EditIssueForm {
    repo: String,
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    labels: String,
    #[serde(default)]
    assignees: String,
    /// Blank means "no milestone" — a `<select>` option with an empty
    /// value, same "empty clears it" convention `EditIssueRequest::milestone`'s
    /// own doc comment describes. A non-empty value that fails to parse
    /// (a hand-rolled POST) is treated the same as blank rather than
    /// 400ing.
    #[serde(default)]
    milestone: String,
    /// Same "empty is none" convention as [`NewIssueForm`]'s.
    #[serde(default)]
    priority: String,
    #[serde(default)]
    kind: String,
    /// The issue's version when the form was rendered.
    #[serde(default)]
    version: String,
    #[serde(default)]
    csrf: String,
}

pub(crate) async fn handler_edit_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<EditIssueForm>,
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

    let milestone = form.milestone.trim().parse::<u64>().ok();
    let req = EditIssueRequest {
        actor: me.username.clone(),
        title: form.title,
        body: normalize_newlines(&form.body).into_owned(),
        labels_csv: form.labels,
        assignees_csv: form.assignees,
        milestone,
        priority: super::fields::submitted(&form.priority).map(str::to_string),
        kind: super::fields::submitted(&form.kind).map(str::to_string),
        parent: None,
        time_estimate: None,
        confidential: None,
        expected_version: tracker_client::expected_version(form.version),
    };
    let back = repo_link(&name, "issue", "").number(form.number).to_string();
    // A refusal goes back to the form, where `composer.js` offers the text again.
    let editing = format!("{back}&edit=1");
    let typed = [("edit_title", req.title.as_str())];
    let ok = tracker_client::edit_issue(tracker, &resolved.uid, &viewer, form.number, &req)
        .await
        .map_err(|e| tracker_client::edit_error(&headers, &editing, locale, e).keeping(&headers, &typed))?;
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
