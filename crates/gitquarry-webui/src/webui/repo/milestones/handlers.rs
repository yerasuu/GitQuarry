//! The `/_milestones*` mutation handlers [`super`]'s view POSTs to.
//! Top-level routes, not nested under the repo's own `/{*repo}` path —
//! same shape as `/_issues`/`/_pulls` (`pulls::handlers`'s own doc comment
//! explains why).

use crate::webui::repo::bulk::BulkForm;
use crate::webui::repo::{Purpose, require_unarchived, writable_repo};
use crate::webui::{
    AppError, State_, effective_locale, repo_link, require_csrf, require_login, tracker_client, url_encode,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_core::validate;
use gitquarry_i18n::Locale;
use gitquarry_wire::tracker::EditMilestoneRequest;

fn tracker_unavailable(locale: Locale) -> AppError {
    AppError::service_unavailable(anyhow::anyhow!(
        "{}",
        gitquarry_i18n::shared::tracker::tracker_not_configured(locale)
    ))
}

/// Resolves `repo` and checks the caller can see it, the same gate
/// `issues::handlers::resolve_target` applies: these top-level routes never
/// pass through `handler_repo`'s own [`can_view_repo`](crate::webui::repo::can_view_repo). A rejection is 404,
/// not 403, so a refused write doesn't confirm that a private repo exists.
/// An archived repo is refused too.
async fn resolve_target(
    ctx: &AppContext,
    headers: &HeaderMap,
    repo: &str,
    locale: Locale,
) -> Result<(gitquarry_core::app::ResolvedRepo, String), AppError> {
    let name = validate::sanitize_path(repo).map_err(AppError::bad_request)?;
    let repo = writable_repo(ctx, headers, &name, Purpose::View, locale).await?;
    require_unarchived(&repo.config, locale)?;
    Ok((repo.resolved, name))
}

/// `Err` if `me` isn't at least `Developer` on `repo_name` — same bar
/// [`crate::webui::repo::pulls::handlers`] gates merging with, reused here
/// since a milestone is repo management, not owned by whoever created it
/// (see [`super::can_manage`]'s own doc comment).
async fn require_developer_permission(
    ctx: &AppContext,
    me: &User,
    repo_name: &str,
    locale: Locale,
) -> Result<(), AppError> {
    let perm =
        gitquarry_core::auth::access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, me, repo_name)
            .await?;
    if perm < Some(Permission::Developer) {
        return Err(AppError::forbidden(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::write_permission_required(locale)
        )));
    }
    Ok(())
}

fn check_ok(ok: bool, locale: Locale) -> Result<(), AppError> {
    if !ok {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::cas_conflict(locale)
        )));
    }
    Ok(())
}

#[derive(serde::Deserialize)]
pub(crate) struct CreateMilestoneForm {
    repo: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    due_date: String,
    #[serde(default)]
    start_date: String,
    #[serde(default)]
    csrf: String,
}

pub(crate) async fn handler_create_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<CreateMilestoneForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_developer_permission(&ctx, &me, &name, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;

    let milestone = tracker_client::create_milestone(
        tracker,
        &resolved.uid,
        &viewer,
        &form.title,
        &validate::normalize_newlines(&form.description),
        &form.due_date,
        &form.start_date,
    )
    .await
    .map_err(tracker_client::app_error)?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "milestone.create",
        &format!("{name}#{}", milestone.number),
        None,
    )
    .await;
    Ok(Redirect::to(&repo_link(&name, "milestones", "").to_string()).into_response())
}

#[derive(serde::Deserialize)]
pub(crate) struct EditMilestoneForm {
    repo: String,
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    due_date: String,
    #[serde(default)]
    start_date: String,
    /// The milestone's version when the form was rendered.
    #[serde(default)]
    version: String,
    #[serde(default)]
    csrf: String,
}

pub(crate) async fn handler_edit_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<EditMilestoneForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_developer_permission(&ctx, &me, &name, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;

    let req = EditMilestoneRequest {
        title: form.title,
        description: validate::normalize_newlines(&form.description).into_owned(),
        due_date: form.due_date,
        start_date: form.start_date,
        expected_version: tracker_client::expected_version(form.version),
    };
    let back = repo_link(&name, "milestones", "").to_string();
    let ok = tracker_client::edit_milestone(tracker, &resolved.uid, &viewer, form.number, &req)
        .await
        .map_err(|e| tracker_client::edit_error(&headers, &back, locale, e))?;
    check_ok(ok, locale)?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "milestone.edit",
        &format!("{name}#{}", form.number),
        None,
    )
    .await;
    Ok(Redirect::to(&back).into_response())
}

#[derive(serde::Deserialize)]
pub(crate) struct MilestoneActionForm {
    repo: String,
    number: u64,
    #[serde(default)]
    csrf: String,
}

pub(crate) async fn handler_close_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<MilestoneActionForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_developer_permission(&ctx, &me, &name, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;

    let ok = tracker_client::close_milestone(tracker, &resolved.uid, &viewer, form.number)
        .await
        .map_err(tracker_client::app_error)?;
    check_ok(ok, locale)?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "milestone.close",
        &format!("{name}#{}", form.number),
        None,
    )
    .await;
    Ok(Redirect::to(&repo_link(&name, "milestones", "").to_string()).into_response())
}

pub(crate) async fn handler_reopen_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<MilestoneActionForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_developer_permission(&ctx, &me, &name, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;

    let ok = tracker_client::reopen_milestone(tracker, &resolved.uid, &viewer, form.number)
        .await
        .map_err(tracker_client::app_error)?;
    check_ok(ok, locale)?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        "milestone.reopen",
        &format!("{name}#{}", form.number),
        None,
    )
    .await;
    Ok(Redirect::to(&repo_link(&name, "milestones", "").to_string()).into_response())
}

/// Best-effort per milestone, same tolerance every other bulk handler in
/// this codebase already accepts: one already-in-that-state milestone in
/// the selection doesn't abort the rest of the batch.
pub(crate) async fn handler_bulk_post(
    State(ctx): State_,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let form = BulkForm::parse(&body);
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (resolved, name) = resolve_target(&ctx, &headers, &form.repo, locale).await?;
    require_developer_permission(&ctx, &me, &name, locale).await?;
    form.require_within_cap()?;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;

    if !matches!(form.action.as_str(), "close" | "reopen") {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::unknown_action(locale, &form.action)
        )));
    }
    let mut applied = 0usize;
    for number in &form.numbers {
        let result = if form.action == "close" {
            tracker_client::close_milestone(tracker, &resolved.uid, &viewer, *number).await
        } else {
            tracker_client::reopen_milestone(tracker, &resolved.uid, &viewer, *number).await
        };
        if result.is_ok_and(|ok| ok) {
            applied += 1;
        }
    }

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        &format!("milestone.bulk_{}", form.action),
        &name,
        Some(format!("{applied}/{} milestone(s)", form.numbers.len())),
    )
    .await;
    Ok(Redirect::to(&repo_link(&name, "milestones", "").to_string()).into_response())
}
