use super::{require_manage_permission, resolve_target, tracker_unavailable};
use crate::webui::{
    ASYNC_HEADER, AppError, State_, csrf_field, effective_locale, repo_link, require_csrf, require_login,
    tracker_client, url_encode,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Redirect, Response};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_i18n::Locale;
use gitquarry_wire::tracker::IssueStatus;

/// Async (`data-async`/`data-async-target="#issue-actions"`, see
/// `ASYNC_HEADER`'s own doc comment) response for close/reopen: the
/// `#issue-actions` fragment reflecting whatever the issue's state is *now*
/// (re-fetched, not assumed from the request that just mutated it) — same
/// shape as `pulls::handlers::async_pr_actions_response`.
async fn async_issue_actions_response(
    ctx: &AppContext,
    headers: &HeaderMap,
    resolved: &ResolvedRepo,
    repo_name: &str,
    number: u64,
    locale: Locale,
) -> Result<Response, AppError> {
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let Some(issue) = tracker_client::get_issue(tracker, &resolved.uid, number).await? else {
        return Err(AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::tracker::issue_not_found(locale, number)
        )));
    };
    let can_manage = super::can_manage(ctx, headers, repo_name, &issue.author).await?;
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    let open_children = if can_manage && issue.status == IssueStatus::Open {
        tracker_client::issue_relations(tracker, &resolved.uid, number)
            .await?
            .and_then(|relations| super::open_children(&relations))
    } else {
        None
    };
    let actions = super::render_issue_actions(
        &issue,
        &config,
        can_manage,
        open_children.as_deref(),
        repo_name,
        &csrf_field(headers),
        locale,
    );
    Ok(Html(actions.into_string()).into_response())
}

#[derive(serde::Deserialize)]
pub(crate) struct IssueActionForm {
    repo: String,
    number: u64,
    #[serde(default)]
    csrf: String,
}

pub(crate) async fn handler_close_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<IssueActionForm>,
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

    let ok = tracker_client::close_issue(tracker, &resolved.uid, form.number, &me.username)
        .await
        .map_err(tracker_client::app_error)?;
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
        "issue.close",
        &format!("{name}#{}", form.number),
        None,
    )
    .await;
    if headers.contains_key(ASYNC_HEADER) {
        return async_issue_actions_response(&ctx, &headers, &resolved, &name, form.number, locale).await;
    }
    Ok(Redirect::to(&repo_link(&name, "issue", "").number(form.number).to_string()).into_response())
}

pub(crate) async fn handler_reopen_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<IssueActionForm>,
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

    let ok = tracker_client::reopen_issue(tracker, &resolved.uid, form.number, &me.username)
        .await
        .map_err(tracker_client::app_error)?;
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
        "issue.reopen",
        &format!("{name}#{}", form.number),
        None,
    )
    .await;
    if headers.contains_key(ASYNC_HEADER) {
        return async_issue_actions_response(&ctx, &headers, &resolved, &name, form.number, locale).await;
    }
    Ok(Redirect::to(&repo_link(&name, "issue", "").number(form.number).to_string()).into_response())
}

#[derive(serde::Deserialize)]
pub(crate) struct IssueTransitionForm {
    repo: String,
    number: u64,
    /// A workflow state id; tracker refuses one the repo doesn't have.
    state: String,
    #[serde(default)]
    csrf: String,
}

/// Same author-or-`Developer` bar as close/reopen: a transition into a
/// terminal state is a close by another name.
pub(crate) async fn handler_transition_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<IssueTransitionForm>,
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

    let ok = tracker_client::transition_issue(tracker, &resolved.uid, form.number, &me.username, &form.state)
        .await
        .map_err(tracker_client::app_error)?;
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
        "issue.transition",
        &format!("{name}#{}", form.number),
        Some(form.state),
    )
    .await;
    if headers.contains_key(ASYNC_HEADER) {
        return async_issue_actions_response(&ctx, &headers, &resolved, &name, form.number, locale).await;
    }
    Ok(Redirect::to(&repo_link(&name, "issue", "").number(form.number).to_string()).into_response())
}
