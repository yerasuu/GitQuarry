use super::{resolve_target, tracker_unavailable};
use crate::webui::repo::issues::detail::confidential;
use crate::webui::{
    AppError, State_, effective_locale, repo_link, require_csrf, require_login, tracker_client, url_encode,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_wire::tracker::{IssueChangeRequest, IssueFieldChange};

#[derive(serde::Deserialize)]
pub(crate) struct ConfidentialForm {
    repo: String,
    number: u64,
    /// `"1"` makes it confidential and `"0"` public. Required, so that a form
    /// that lost it publishes nothing.
    enabled: String,
    /// The version of the issue and its thread when the form was rendered.
    #[serde(default)]
    version: String,
    #[serde(default)]
    csrf: String,
}

/// Only for whoever sees every confidential issue of the repo: the author and
/// the assignees of one don't decide who else reads it.
pub(crate) async fn handler_confidential_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<ConfidentialForm>,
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
    let wanted = match form.enabled.as_str() {
        "1" => true,
        "0" => false,
        other => {
            return Err(AppError::bad_request(anyhow::anyhow!(
                "{}",
                gitquarry_i18n::shared::unknown_action(locale, other)
            )));
        }
    };
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;
    let Some(issue) = tracker_client::get_issue(tracker, &resolved.uid, &viewer, form.number).await? else {
        return Err(AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::tracker::issue_not_found(locale, form.number)
        )));
    };
    if !viewer.sees_confidential() {
        return Err(AppError::forbidden(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::write_permission_required(locale)
        )));
    }
    let back = repo_link(&name, "issue", "").number(form.number).to_string();
    if issue.confidential == wanted {
        return Ok(Redirect::to(&back).into_response());
    }
    // Publishing is agreed to for what was shown, which tracker checks in the
    // write. Hiding it is never put off: whatever changed is better hidden too.
    let confirmed_version = tracker_client::expected_version(form.version).filter(|_| !wanted);
    let ask_again = || {
        let notice = gitquarry_i18n::web::repo::issues::make_public_changed(locale);
        let confirm = confidential::link(&name, form.number, wanted);
        AppError::flash_back(&headers, &confirm, anyhow::anyhow!("{notice}"))
    };
    if !wanted && confirmed_version.is_none() {
        return Err(ask_again());
    }

    let change = IssueChangeRequest {
        actor: me.username,
        change: IssueFieldChange::SetConfidential(wanted),
        confirmed_version,
    };
    let send = || tracker_client::change_issue(tracker, &resolved.uid, &viewer, form.number, &change);
    let ok = tracker_client::admitting_confidential(&ctx, send).await.map_err(|e| {
        let changed = e
            .downcast_ref::<tracker_client::TrackerRefusal>()
            .is_some_and(tracker_client::TrackerRefusal::is_edit_conflict);
        if changed && !wanted {
            ask_again()
        } else {
            tracker_client::app_error(e)
        }
    })?;
    if !ok && !wanted {
        return Err(ask_again());
    }
    if !ok {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::cas_conflict(locale)
        )));
    }

    let action = if wanted {
        "issue.make_confidential"
    } else {
        "issue.make_public"
    };
    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &change.actor,
        action,
        &format!("{name}#{}", form.number),
        None,
    )
    .await;
    Ok(Redirect::to(&back).into_response())
}
