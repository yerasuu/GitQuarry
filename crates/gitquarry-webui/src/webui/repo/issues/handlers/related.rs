use super::relations::parse_issue_numbers;
use super::{is_developer, refused, require_manage_permission, resolve_target, tracker_unavailable};
use crate::webui::{
    AppError, State_, effective_locale, repo_link, require_csrf, require_login, tracker_client, url_encode,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_wire::tracker::EditRelatedIssuesRequest;

#[derive(serde::Deserialize)]
pub(crate) struct RelatedForm {
    repo: String,
    number: u64,
    /// Comma-separated issue numbers, each with or without `#`.
    #[serde(default)]
    related: String,
    /// What `related` held when the page was rendered.
    #[serde(default)]
    was: String,
    #[serde(default)]
    csrf: String,
}

/// Same author-or-`Developer` bar as editing the issue. The other issue of
/// each link is tracker's to check, against `is_moderator`.
pub(crate) async fn handler_related_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<RelatedForm>,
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
    let typed = [("related", form.related.as_str())];
    let back = |e: AppError| e.sent_back(&headers, &page).keeping(&headers, &typed);
    let mut add = parse_issue_numbers(&form.related, locale).map_err(back)?;
    let mut remove = parse_issue_numbers(&form.was, locale)?;
    let kept: Vec<u64> = add.iter().copied().filter(|n| remove.contains(n)).collect();
    add.retain(|n| !kept.contains(n));
    remove.retain(|n| !kept.contains(n));
    if add.is_empty() && remove.is_empty() {
        return Ok(Redirect::to(&page).into_response());
    }

    let request = EditRelatedIssuesRequest {
        is_moderator: is_developer(&ctx, &me, &name).await?,
        actor: me.username,
        add,
        remove,
        dry_run: false,
    };
    tracker_client::edit_related_issues(tracker, &resolved.uid, form.number, &request)
        .await
        .map_err(|e| refused(&headers, &page, e).keeping(&headers, &typed))?;

    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &request.actor,
        "issue.related",
        &format!("{name}#{}", form.number),
        None,
    )
    .await;
    Ok(Redirect::to(&page).into_response())
}
