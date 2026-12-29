use super::{is_developer, refused, require_manage_permission, resolve_target, tracker_unavailable};
use crate::webui::{
    AppError, State_, effective_locale, repo_link, require_csrf, require_login, tracker_client, url_encode,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::EditIssueRelationsRequest;

#[derive(serde::Deserialize)]
pub(crate) struct IssueRelationsForm {
    repo: String,
    number: u64,
    /// An issue number, with or without `#`; blank clears it.
    #[serde(default)]
    parent: String,
    /// Comma-separated issue numbers, each with or without `#`.
    #[serde(default)]
    blocks: String,
    #[serde(default)]
    blocked_by: String,
    #[serde(default)]
    estimate: String,
    #[serde(default)]
    csrf: String,
}

pub(super) fn parse_issue_number(raw: &str, locale: Locale) -> Result<u64, AppError> {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('#')
        .unwrap_or(trimmed)
        .parse()
        .map_err(|_| AppError::bad_request(anyhow::anyhow!("{}", t::not_an_issue_number(locale, trimmed))))
}

pub(in crate::webui::repo) fn parse_issue_numbers(csv: &str, locale: Locale) -> Result<Vec<u64>, AppError> {
    csv.split(',')
        .filter(|part| !part.trim().is_empty())
        .map(|part| parse_issue_number(part, locale))
        .collect()
}

/// Turns the form's free text into numbers and nothing more; whether they
/// name issues of this repo, repeat, or close a loop is tracker's to refuse.
fn relations_request(
    form: &IssueRelationsForm,
    actor: &str,
    is_moderator: bool,
    locale: Locale,
) -> Result<EditIssueRelationsRequest, AppError> {
    let parent = match form.parent.trim() {
        "" => None,
        raw => Some(parse_issue_number(raw, locale)?),
    };
    let estimate = match form.estimate.trim() {
        "" => None,
        raw => Some(
            raw.parse()
                .map_err(|_| AppError::bad_request(anyhow::anyhow!("{}", t::estimate_not_a_number(locale, raw))))?,
        ),
    };
    Ok(EditIssueRelationsRequest {
        actor: actor.to_string(),
        parent,
        blocks: parse_issue_numbers(&form.blocks, locale)?,
        blocked_by: parse_issue_numbers(&form.blocked_by, locale)?,
        estimate,
        is_moderator,
    })
}

/// Same author-or-`Developer` bar as editing the issue itself. The other
/// side of each pair is tracker's to check, against `is_moderator`: only it
/// knows which other issues the mirror writes will actually touch.
pub(crate) async fn handler_relations_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<IssueRelationsForm>,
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
    let is_moderator = is_developer(&ctx, &me, &name).await?;
    let page = repo_link(&name, "issue", "").number(form.number).to_string();
    let typed = [
        ("parent", form.parent.as_str()),
        ("blocks", &form.blocks),
        ("blocked_by", &form.blocked_by),
        ("estimate", &form.estimate),
    ];
    let request = relations_request(&form, &me.username, is_moderator, locale)
        .map_err(|e| e.sent_back(&headers, &page).keeping(&headers, &typed))?;

    let ok = tracker_client::edit_issue_relations(tracker, &resolved.uid, form.number, &request)
        .await
        .map_err(|e| refused(&headers, &page, e).keeping(&headers, &typed))?;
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
        "issue.relations",
        &format!("{name}#{}", form.number),
        None,
    )
    .await;
    Ok(Redirect::to(&page).into_response())
}
