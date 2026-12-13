//! `/_issues/bulk`: one action applied to every issue selected on the list.

use super::{resolve_target, tracker_unavailable};
use crate::webui::repo::bulk::BulkForm;
use crate::webui::{AppError, State_, effective_locale, require_csrf, require_login, tracker_client, url_encode};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_i18n::Locale;

/// `Err` if `me` isn't `Developer`+ on `repo_name` — unlike
/// [`require_manage_permission`], no per-issue author exemption: a bulk
/// selection can span issues filed by different people, so this checks the
/// one thing that's true (or not) for the whole batch at once, same
/// `Developer`+ bar `render_issues_list`'s own checkbox column is gated on.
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

/// Best-effort per issue: one bad number (already in the requested state,
/// deleted mid-flight, whatever) doesn't abort the rest of the batch — the
/// whole point of a bulk action is that most of a large selection
/// succeeding is more useful than an all-or-nothing transaction over
/// several unrelated issues. The redirect target's flash message has no
/// per-item detail either way, so a partial failure is silent by design.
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

    if !matches!(form.action.as_str(), "close" | "reopen") {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::unknown_action(locale, &form.action)
        )));
    }
    let mut applied = 0usize;
    for number in &form.numbers {
        let result = if form.action == "close" {
            tracker_client::close_issue(tracker, &resolved.uid, *number).await
        } else {
            tracker_client::reopen_issue(tracker, &resolved.uid, *number).await
        };
        if result.is_ok_and(|ok| ok) {
            applied += 1;
        }
    }

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        &format!("issue.bulk_{}", form.action),
        &name,
        Some(format!("{applied}/{} issue(s)", form.numbers.len())),
    )
    .await;
    Ok(Redirect::to(&format!("/{}?view=issues", url_encode(&name))).into_response())
}
