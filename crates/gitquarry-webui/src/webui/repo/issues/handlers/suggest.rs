use super::resolve_readable;
use crate::auth::web::login;
use crate::webui::{AppError, State_, effective_locale, tracker_client};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::{Group, Permission, User};
use gitquarry_core::domain::repo_lookup::NamedRepo;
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
/// not read the answer anyway. An account over its lookup rate gets a bare
/// 429 before the repo or the tracker is read.
async fn require_session(ctx: &gitquarry_core::app::AppContext, headers: &HeaderMap) -> Result<User, Box<Response>> {
    let cross_site = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v != "same-origin" && v != "none");
    if cross_site {
        return Err(Box::new(StatusCode::FORBIDDEN.into_response()));
    }
    let me = login::current_user(ctx, headers)
        .await
        .ok_or_else(|| Box::new(StatusCode::UNAUTHORIZED.into_response()))?;
    if !ctx.suggest_rate_limiter.check(&me.username) {
        let refusal = (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "60")]);
        return Err(Box::new(refusal.into_response()));
    }
    Ok(me)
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
    let me = match require_session(&ctx, &headers).await {
        Ok(user) => user,
        Err(refusal) => return Ok(*refusal),
    };
    let locale = effective_locale(&ctx, &headers).await;
    let q = checked_query(&params.q, locale)?;
    let (NamedRepo { resolved, .. }, _name) = resolve_readable(&ctx, &headers, &params.repo, locale).await?;
    let Some(tracker) = &ctx.tracker else {
        return Err(super::tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer_for(&ctx, &me, &resolved).await?;
    let mut issues = tracker_client::search_issues(tracker, &resolved.uid, &viewer, &q, MAX_SUGGESTIONS)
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
/// per-repo permission (or a legacy team scoped to it) or the owner of a
/// personal namespace. Members of the repo's group chain are added only for a
/// caller who may read that member list on `/_group/<path>` (a global admin
/// or a group member), so a grant on this one repo never reveals the group.
/// The instance's user list is never searched, so the endpoint can't be used
/// to enumerate accounts.
///
/// Only a caller entitled to see who holds a grant (see [`may_list_members`])
/// gets names; anyone else who can merely view the repo gets `[]`, the same
/// answer as a query matching nobody.
pub(crate) async fn handler_users_suggest(
    State(ctx): State_,
    headers: HeaderMap,
    Query(params): Query<SuggestParams>,
) -> Result<Response, AppError> {
    let me = match require_session(&ctx, &headers).await {
        Ok(me) => me,
        Err(refusal) => return Ok(*refusal),
    };
    let locale = effective_locale(&ctx, &headers).await;
    let q = checked_query(&params.q, locale)?;
    let (NamedRepo { resolved, .. }, name) = resolve_readable(&ctx, &headers, &params.repo, locale).await?;
    let backend = ctx.backend();
    let namespace = name.rsplit_once('/').map(|(ns, _)| ns);
    let chain = match namespace {
        Some(ns) => access::ancestor_group_chain(backend.as_ref(), &ctx.cipher, ns).await?,
        None => Vec::new(),
    };

    let (config, _etag) = resolved.remote.get_repo_config().await?;
    // The group or account of that name may have taken it from the one the repo is of.
    let over = access::groups_over(&chain, &name, Some(&config));

    // The candidates are gathered even for a caller about to get `[]`, so
    // "not entitled" costs the same as "entitled, nothing matches" and the
    // response time doesn't tell the two apart.
    let mut names = BTreeSet::new();
    // One that can't be read has no name to suggest.
    let granted = access::list_repo_permissions(&backend, &ctx.cipher, &resolved.uid).await?;
    for (user, _perm) in granted.items {
        names.insert(user.username);
    }
    // Group members are only reachable through the group chain, not through
    // a grant on this repo, so they are listed just for the callers who may
    // read that member list on `/_group/<path>`. Otherwise a lone per-repo
    // Reporter grant would enumerate the whole group.
    let sees_group = access::can_see_group(Some(&me), over);
    let mut uids: BTreeSet<Uid> = BTreeSet::new();
    for group in over {
        if sees_group {
            uids.extend(group.effective_members().into_keys());
        }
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
    if let Some(namespace) = namespace
        && let Some(owner) = access::get_user(backend.as_ref(), &ctx.cipher, namespace).await?.0
        && access::owns_by_name(&owner, &name, Some(&config))
    {
        names.insert(owner.username);
    }
    let entitled = may_list_members(
        &me,
        over,
        access::owns_by_name(&me, &name, Some(&config)),
        &resolved.uid,
    );
    let found: Vec<_> = names
        .into_iter()
        .filter(|n| entitled && n.to_lowercase().starts_with(&q))
        .take(MAX_SUGGESTIONS)
        .map(|n| json!({ "username": n }))
        .collect();
    Ok(json_no_store(found.into()))
}

/// Whether `me` may see who holds a grant on the repo `repo_uid`: a global
/// admin, the owner of its personal namespace (`owns`), a member of the groups it belongs to (`chain`) at
/// any tier, or someone granted at least `Reporter` on the repo itself,
/// explicitly or through a legacy team scoped to it. This is the right to see
/// the repo's own grantees; the group's wider member list stays behind the
/// stricter `/_group/<path>` rule.
///
/// Deliberately not `access::effective_permission_for_user`: that falls back
/// to `default_permission`, which every account may carry and which says
/// nothing about belonging to the repo.
fn may_list_members(me: &User, chain: &[Group], owns: bool, repo_uid: &Uid) -> bool {
    me.is_admin
        || owns
        || me.repos.get(repo_uid) >= Some(&Permission::Reporter)
        || chain.iter().any(|g| {
            g.role_of(&me.uid).is_some() || g.legacy_repo_role(&me.uid, repo_uid) >= Some(Permission::Reporter)
        })
}
