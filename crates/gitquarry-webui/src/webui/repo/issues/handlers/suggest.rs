use super::resolve_target;
use crate::auth::web::login;
use crate::webui::{AppError, State_, effective_locale, tracker_client};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_core::auth::access;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::web::repo::issues as t;
use serde_json::json;
use std::collections::BTreeSet;

/// Most suggestions either endpoint returns; the dropdown is a shortcut, not
/// a search page.
const MAX_SUGGESTIONS: usize = 10;

/// Longest `q` accepted, in characters. Bounds the work and the URL.
const MAX_QUERY_CHARS: usize = 64;

#[derive(serde::Deserialize)]
pub(crate) struct SuggestParams {
    repo: String,
    #[serde(default)]
    q: String,
}

/// Ends the request early the way `handler_preview_post` does for the same
/// reason: a `fetch` follows a login redirect and would show the login page
/// as a suggestion list, so anonymous callers get a bare 401. A cross-site
/// request is refused too, although without CORS headers a foreign page could
/// not read the answer anyway.
async fn require_session(ctx: &gitquarry_core::app::AppContext, headers: &HeaderMap) -> Option<StatusCode> {
    let cross_site = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v != "same-origin" && v != "none");
    if cross_site {
        return Some(StatusCode::FORBIDDEN);
    }
    login::current_user(ctx, headers)
        .await
        .is_none()
        .then_some(StatusCode::UNAUTHORIZED)
}

fn json_no_store(value: serde_json::Value) -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        value.to_string(),
    )
        .into_response()
}

fn checked_query(raw: &str, locale: gitquarry_i18n::Locale) -> Result<String, AppError> {
    if raw.chars().count() > MAX_QUERY_CHARS {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            t::composer_suggest_too_long(locale, MAX_QUERY_CHARS)
        )));
    }
    Ok(raw.trim_start_matches(['#', '@']).to_lowercase())
}

/// `GET /_issues/suggest?repo=&q=` — up to ten issues of `repo` whose number
/// starts with `q` or whose title contains it, as `[{number, title}]`, for
/// `composer.js`'s `#` completion.
///
/// Needs a session and view access to `repo` (404 otherwise), so a title
/// never reaches someone who could not open the issue itself.
pub(crate) async fn handler_issues_suggest(
    State(ctx): State_,
    headers: HeaderMap,
    Query(params): Query<SuggestParams>,
) -> Result<Response, AppError> {
    if let Some(refusal) = require_session(&ctx, &headers).await {
        return Ok(refusal.into_response());
    }
    let locale = effective_locale(&ctx, &headers).await;
    let q = checked_query(&params.q, locale)?;
    let (resolved, _name) = resolve_target(&ctx, &headers, &params.repo, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(super::tracker_unavailable(locale));
    };
    let mut issues = tracker_client::list_issues(tracker, &resolved.uid, None)
        .await
        .map_err(tracker_client::app_error)?;
    issues.sort_by_key(|i| std::cmp::Reverse(i.number));
    let found: Vec<_> = issues
        .iter()
        .filter(|i| q.is_empty() || i.number.to_string().starts_with(&q) || i.title.to_lowercase().contains(&q))
        .take(MAX_SUGGESTIONS)
        .map(|i| json!({ "number": i.number, "title": i.title }))
        .collect();
    Ok(json_no_store(found.into()))
}

/// `GET /_users/suggest?repo=&q=` — up to ten usernames starting with `q`,
/// as `[{username}]`, for the `@` completion.
///
/// Candidates are only people holding a grant on `repo`: an explicit
/// per-repo permission, membership of the repo's group chain, or the owner of
/// a personal namespace. The instance's user list is never searched, so the
/// endpoint can't be used to enumerate accounts.
pub(crate) async fn handler_users_suggest(
    State(ctx): State_,
    headers: HeaderMap,
    Query(params): Query<SuggestParams>,
) -> Result<Response, AppError> {
    if let Some(refusal) = require_session(&ctx, &headers).await {
        return Ok(refusal.into_response());
    }
    let locale = effective_locale(&ctx, &headers).await;
    let q = checked_query(&params.q, locale)?;
    let (resolved, name) = resolve_target(&ctx, &headers, &params.repo, locale).await?;
    let backend = ctx.backend();

    let mut names = BTreeSet::new();
    for (user, _perm) in access::list_repo_permissions(&backend, &ctx.cipher, &resolved.uid).await? {
        names.insert(user.username);
    }
    if let Some((namespace, _)) = name.rsplit_once('/') {
        let chain = access::ancestor_group_chain(backend.as_ref(), &ctx.cipher, namespace).await?;
        let mut uids: BTreeSet<Uid> = BTreeSet::new();
        for group in &chain {
            uids.extend(group.effective_members().into_keys());
            let scoped = group
                .legacy_teams
                .iter()
                .filter(|team| team.repos.as_ref().is_some_and(|repos| repos.contains(&resolved.uid)));
            for team in scoped {
                uids.extend(team.members.iter().cloned());
            }
        }
        for uid in uids {
            if let Some(user) = access::resolve_user_uid(backend.as_ref(), &ctx.cipher, &uid).await? {
                names.insert(user.username);
            }
        }
        if let Some(owner) = access::get_user(backend.as_ref(), &ctx.cipher, namespace).await?.0 {
            names.insert(owner.username);
        }
    }
    let found: Vec<_> = names
        .into_iter()
        .filter(|n| n.to_lowercase().starts_with(&q))
        .take(MAX_SUGGESTIONS)
        .map(|n| json!({ "username": n }))
        .collect();
    Ok(json_no_store(found.into()))
}
