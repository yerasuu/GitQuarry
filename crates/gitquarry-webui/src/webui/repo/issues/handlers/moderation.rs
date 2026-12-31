use super::{is_developer, resolve_target, tracker_unavailable};
use crate::webui::{
    AppError, State_, effective_locale, repo_link, require_csrf, require_login, tracker_client, url_encode,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::tracker_client::TrackerRefusal;
use gitquarry_wire::tracker::{IssueFlagDto, IssueFlagRequest};

#[derive(serde::Deserialize)]
pub(crate) struct IssueFlagForm {
    repo: String,
    number: u64,
    /// `"1"` sets the flag, anything else clears it, so a form names the
    /// state it asks for and a double submit doesn't toggle it back.
    #[serde(default)]
    enabled: String,
    /// The issue's version when the form was rendered.
    #[serde(default)]
    version: String,
    #[serde(default)]
    csrf: String,
}

pub(crate) async fn handler_lock_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<IssueFlagForm>,
) -> Result<Response, AppError> {
    set_flag(ctx, headers, form, IssueFlagDto::Locked).await
}

pub(crate) async fn handler_pin_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<IssueFlagForm>,
) -> Result<Response, AppError> {
    set_flag(ctx, headers, form, IssueFlagDto::Pinned).await
}

/// Tracker holds the `Developer` bar and the pin cap; this only resolves who
/// `me` is on the repo for it.
async fn set_flag(
    ctx: std::sync::Arc<gitquarry_core::app::AppContext>,
    headers: HeaderMap,
    form: IssueFlagForm,
    flag: IssueFlagDto,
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
    let enabled = form.enabled == "1";
    let req = IssueFlagRequest {
        actor: me.username.clone(),
        is_moderator: is_developer(&ctx, &me, &name).await?,
        flag,
        enabled,
        expected_version: tracker_client::expected_version(form.version),
    };
    let back = repo_link(&name, "issue", "").number(form.number).to_string();
    let ok = tracker_client::set_issue_flag(tracker, &resolved.uid, &viewer, form.number, &req)
        .await
        .map_err(|e| {
            if e.downcast_ref::<TrackerRefusal>()
                .is_some_and(TrackerRefusal::is_limit_reached)
            {
                let notice = gitquarry_i18n::web::repo::issues::pin_limit_reached(
                    locale,
                    gitquarry_wire::tracker::MAX_PINNED_ISSUES,
                );
                return AppError::flash_back(&headers, &back, anyhow::anyhow!("{notice}"));
            }
            tracker_client::edit_error(&headers, &back, locale, e)
        })?;
    if !ok {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::cas_conflict(locale)
        )));
    }

    let action = match (flag, enabled) {
        (IssueFlagDto::Locked, true) => "issue.lock",
        (IssueFlagDto::Locked, false) => "issue.unlock",
        (IssueFlagDto::Pinned, true) => "issue.pin",
        (IssueFlagDto::Pinned, false) => "issue.unpin",
    };
    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        action,
        &format!("{name}#{}", form.number),
        None,
    )
    .await;
    Ok(Redirect::to(&back).into_response())
}
