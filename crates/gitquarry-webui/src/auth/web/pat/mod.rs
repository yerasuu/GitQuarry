//! `/_account/pat`: self-service local personal access tokens, either for
//! git-smart-HTTP clone/push or for `/_api/v1` — separate from [`super::security`] (SSH keys/
//! password/2FA) and from federation's own fine-grained tokens at
//! `/_account/tokens` (proxied, needs `[federation]` configured). This page
//! works with core alone: [`gitquarry_core::auth::domain::pat`] never
//! touches `ctx.federation`.
//!
//! No username in the URL: always the logged-in session's own tokens,
//! resolved server-side, same as every other `/_account/*` section — see
//! `crate::webui::account_settings_page`'s own doc comment.

use super::login;
use crate::webui::PreEscaped;
use crate::webui::repo::{can_list_repo, can_view_repo};
use crate::webui::{
    AppError, Flash, State_, account_settings_page, copy_button, csrf_field, effective_locale, federation_ui_active,
    field, layout_for_viewer, render_flash, require_csrf, require_login, settings_section,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::{
    ADMIN_DEFAULT_LIFETIME_DAYS, DEFAULT_LIFETIME_DAYS, GrantError, Lifetime, LifetimeError, MAX_LIFETIME_DAYS,
};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken, User};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::validate::validate_tree_path;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::auth::pat as t;
use gitquarry_wire::without_contents;
use maud::{Html, html};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub(crate) async fn handler_pat_get(State(ctx): State_, headers: HeaderMap) -> Result<Response, AppError> {
    let user = match require_login(&ctx, &headers, "/_account/pat").await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    let tokens = access::list_tokens_for_owner(ctx.backend().as_ref(), &ctx.cipher, &user.uid).await?;
    let repo_names = repo_uid_to_name_map(&ctx, &headers, &tokens).await;
    let topnav = login::topnav(&ctx, &headers).await;
    let locale = effective_locale(&ctx, &headers).await;
    let content = render_pat_page(
        &tokens,
        &repo_names,
        &csrf_field(&headers),
        None,
        None,
        ctx.api_limits.max_token_lifetime_days(),
        locale,
    );
    let body = account_settings_page("pat", content, federation_ui_active(&ctx), locale).into_string();
    Ok(
        axum::response::Html(layout_for_viewer(&ctx, &headers, "pat", "", &body, &topnav, locale).await)
            .into_response(),
    )
}

/// Every repo uid referenced across `tokens`' `scopes` maps, resolved to
/// its display label ([`crate::webui::repo_label::repo_label`], so a scope
/// reads as the repo's public name) — same purpose as `super::users`'s own
/// `repo_uid_to_name_map`, just scoped to one user's own tokens (expected
/// to stay small, so a plain sequential resolve is fine, no `JoinSet`
/// needed) and display-only: nothing here is submitted back.
///
/// A repo this session may not see listed is left out: a token outlives its
/// owner's access to a repo, and the name may have changed since.
async fn repo_uid_to_name_map(
    ctx: &gitquarry_core::app::AppContext,
    headers: &HeaderMap,
    tokens: &[PersonalAccessToken],
) -> HashMap<Uid, String> {
    let uids: BTreeSet<Uid> = tokens.iter().flat_map(|t| t.scopes.keys().cloned()).collect();
    let mut map = HashMap::new();
    for uid in uids {
        if let Ok(Some((config, _etag))) =
            settings::find_repo_config(ctx.backend().as_ref(), uid.as_str(), &ctx.cipher).await
            && matches!(can_list_repo(ctx, headers, &config.full_name, &config).await, Ok(true))
        {
            map.insert(
                uid,
                crate::webui::repo_label(&config.full_name, config.display_name.as_deref()),
            );
        }
    }
    map
}

/// Parses the create form's `repo:permission, repo2:permission2` text —
/// same syntax `/_users`' bulk per-repo grants already use
/// (`auth::domain::user::parse_repos_field`) — into a scope map. `"*"` is
/// rejected explicitly rather than failing as a repo that doesn't exist: a PAT
/// can never scope to "every repo", same rule federation's own fine-grained
/// tokens follow.
fn parse_scopes_field(entry_list: &str, locale: Locale) -> Result<Vec<(String, Permission)>, String> {
    let mut entries = Vec::new();
    for entry in entry_list.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (repo, perm) = entry.split_once(':').ok_or_else(|| t::invalid_entry(locale, entry))?;
        let repo = repo.trim();
        if repo == "*" {
            return Err(t::no_wildcard(locale));
        }
        let perm = match perm.trim() {
            "guest" => Permission::Guest,
            "reporter" => Permission::Reporter,
            "developer" => Permission::Developer,
            "maintainer" => Permission::Maintainer,
            "owner" => Permission::Owner,
            other => return Err(t::invalid_permission(locale, other)),
        };
        entries.push((repo.to_string(), perm));
    }
    Ok(entries)
}

/// What the page says for a failure that isn't the user's to read; the cause
/// goes to the log.
fn failed(error: &anyhow::Error, locale: Locale) -> String {
    tracing::error!(target: "gitquarry_webui::pat", error = %without_contents(error), "a token request failed");
    gitquarry_i18n::shared::internal_error(locale)
}

/// The uid of the repo the form calls `name`. One this session can't open
/// gets the very answer of one that doesn't exist: the form would otherwise
/// tell any account which private repos there are. `not_found` words that
/// answer, so that it names the field `name` was typed in.
///
/// # Errors
///
/// The message to show, for a repo that isn't there or can't be opened, and
/// for a storage failure.
async fn resolve_repo(
    ctx: &gitquarry_core::app::AppContext,
    headers: &HeaderMap,
    name: &str,
    not_found: fn(Locale, &str) -> String,
    locale: Locale,
) -> Result<Uid, String> {
    let backend = ctx.backend();
    if let Some(uid) = settings::resolve_repo_name(backend.as_ref(), &ctx.cipher, name)
        .await
        .map_err(|e| failed(&e, locale))?
        && let Some((config, _etag)) = settings::find_repo_config(backend.as_ref(), uid.as_str(), &ctx.cipher)
            .await
            .map_err(|e| failed(&e, locale))?
    {
        let viewable = can_view_repo(ctx, headers, name, &config)
            .await
            .map_err(|error| failed(error.cause(), locale))?;
        if viewable {
            return Ok(uid);
        }
    }
    Err(not_found(locale, name))
}

async fn resolve_scopes(
    ctx: &gitquarry_core::app::AppContext,
    headers: &HeaderMap,
    entry_list: &str,
    locale: Locale,
) -> Result<BTreeMap<Uid, Permission>, String> {
    let entries = parse_scopes_field(entry_list, locale)?;
    let mut scopes = BTreeMap::new();
    for (repo, perm) in entries {
        scopes.insert(
            resolve_repo(ctx, headers, &repo, t::repo_not_found, locale).await?,
            perm,
        );
    }
    Ok(scopes)
}

/// Parses the create form's path list, one `repo:path` per line, into each
/// named repo's uid and its paths. Split at the first `:`, which a repo name
/// never holds and a path may. The paths themselves are validated by
/// `domain::pat::create_api`, which also refuses a repo the token doesn't
/// name.
async fn resolve_paths(
    ctx: &gitquarry_core::app::AppContext,
    headers: &HeaderMap,
    lines: &str,
    locale: Locale,
) -> Result<BTreeMap<Uid, BTreeSet<String>>, String> {
    let mut paths = BTreeMap::<Uid, BTreeSet<String>>::new();
    for line in lines.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let (repo, path) = line
            .split_once(':')
            .ok_or_else(|| t::invalid_path_entry(locale, line))?;
        let path = path.trim();
        validate_tree_path(path).map_err(|_| t::invalid_path(locale, path))?;
        let uid = resolve_repo(ctx, headers, repo.trim(), t::path_repo_not_found, locale).await?;
        paths.entry(uid).or_default().insert(path.to_string());
    }
    Ok(paths)
}

#[derive(serde::Deserialize)]
pub(crate) struct PatForm {
    /// Not `action` on the wire: a control named `action` shadows the
    /// `data-async` form's own `.action` property, so `style/app.js` would
    /// post to `[object HTMLInputElement]` (see `webui::actions`).
    #[serde(rename = "pat_action")]
    action: String,
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    uid: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    scopes: String,
    /// Empty for the default, or `30`, `90`, `max`, `never` or `custom`
    /// (then `expires_days`); see [`requested_lifetime`].
    #[serde(default)]
    lifetime: String,
    #[serde(default)]
    expires_days: String,
    /// `git` or `api`; anything else is a git token, the kind every token
    /// was before API tokens existed.
    #[serde(default)]
    kind: String,
    #[serde(default, rename = "repo:read")]
    repo_read: Option<String>,
    #[serde(default, rename = "repo:write")]
    repo_write: Option<String>,
    #[serde(default, rename = "repo:merge")]
    repo_merge: Option<String>,
    #[serde(default, rename = "repo:admin")]
    repo_admin: Option<String>,
    #[serde(default, rename = "tracker:read")]
    tracker_read: Option<String>,
    #[serde(default, rename = "tracker:write")]
    tracker_write: Option<String>,
    #[serde(default, rename = "packages:read")]
    packages_read: Option<String>,
    #[serde(default, rename = "packages:write")]
    packages_write: Option<String>,
    #[serde(default, rename = "account:read")]
    account_read: Option<String>,
    #[serde(default, rename = "account:write")]
    account_write: Option<String>,
    #[serde(default, rename = "admin:read")]
    admin_read: Option<String>,
    #[serde(default, rename = "admin:write")]
    admin_write: Option<String>,
    #[serde(default)]
    paths: String,
}

impl PatForm {
    /// The checked scope boxes; each box is named after its scope.
    fn api_scopes(&self) -> BTreeSet<ApiScope> {
        [
            (ApiScope::RepoRead, &self.repo_read),
            (ApiScope::RepoWrite, &self.repo_write),
            (ApiScope::RepoMerge, &self.repo_merge),
            (ApiScope::RepoAdmin, &self.repo_admin),
            (ApiScope::TrackerRead, &self.tracker_read),
            (ApiScope::TrackerWrite, &self.tracker_write),
            (ApiScope::PackagesRead, &self.packages_read),
            (ApiScope::PackagesWrite, &self.packages_write),
            (ApiScope::AccountRead, &self.account_read),
            (ApiScope::AccountWrite, &self.account_write),
            (ApiScope::AdminRead, &self.admin_read),
            (ApiScope::AdminWrite, &self.admin_write),
        ]
        .into_iter()
        .filter(|(_, checked)| checked.is_some())
        .map(|(scope, _)| scope)
        .collect()
    }
}

pub(crate) async fn handler_pat_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<PatForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, "/_account/pat").await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;

    let mut created = None;
    let outcome = match form.action.as_str() {
        "create" => create_token(&ctx, &headers, &me, &form, locale).await.map(|new| {
            created = Some(new);
            t::token_created(locale)
        }),
        "revoke" => revoke_token(&ctx, &me, &form.uid, locale).await,
        other => Err(gitquarry_i18n::shared::unknown_action(locale, other)),
    };

    let tokens = access::list_tokens_for_owner(ctx.backend().as_ref(), &ctx.cipher, &me.uid).await?;
    let repo_names = repo_uid_to_name_map(&ctx, &headers, &tokens).await;
    let content = render_pat_page(
        &tokens,
        &repo_names,
        &csrf_field(&headers),
        Some(match &outcome {
            Ok(message) => Flash::Ok(message),
            Err(message) => Flash::Err(message),
        }),
        created.as_ref(),
        ctx.api_limits.max_token_lifetime_days(),
        locale,
    );
    // Async (`data-async-target="#pat-body"`, see `crate::webui::ASYNC_HEADER`'s
    // own doc comment) — a created token's one-time secret still shows up
    // fine in the swapped fragment, it just never triggers a real page
    // navigation `create`/`revoke` can leave an F5 warning about.
    if headers.contains_key(crate::webui::ASYNC_HEADER) {
        return Ok(axum::response::Html(content.into_string()).into_response());
    }
    let topnav = login::topnav(&ctx, &headers).await;
    let body = account_settings_page("pat", content, federation_ui_active(&ctx), locale).into_string();
    Ok(
        axum::response::Html(layout_for_viewer(&ctx, &headers, "pat", "", &body, &topnav, locale).await)
            .into_response(),
    )
}

/// A failed [`domain::pat::revoke`] leaves the token either still live or
/// gone with an archived copy behind, and the user has to know which.
async fn revoke_token(
    ctx: &gitquarry_core::app::AppContext,
    me: &User,
    uid: &str,
    locale: Locale,
) -> Result<String, String> {
    // `pat::revoke` passes over a token that isn't there or isn't theirs to
    // revoke, and the audit trail must not say it was.
    let revocable = access::get_pat(ctx.backend().as_ref(), &ctx.cipher, uid)
        .await
        .map_err(|e| failed(&e, locale))?
        .filter(|token| token.owner_uid == me.uid || me.is_admin);
    let outcome = domain::pat::revoke(ctx, &me.uid, uid, me.is_admin).await;
    let left = if outcome.is_ok() {
        Ok(None)
    } else {
        access::get_pat(ctx.backend().as_ref(), &ctx.cipher, uid).await
    };
    if let (Some(token), Ok(None)) = (&revocable, &left) {
        record(ctx, me, "pat.revoke", token).await;
    }
    let Err(error) = outcome else {
        return Ok(t::token_revoked(locale));
    };
    tracing::error!(target: "gitquarry_webui::pat", error = %without_contents(&error), "couldn't revoke a token");
    Err(match left {
        Ok(Some(_)) => t::revoke_failed(locale),
        Ok(None) => t::revoke_copy_left(locale),
        Err(e) => failed(&e, locale),
    })
}

/// The entry `gitquarry token` writes for the same change.
async fn record(ctx: &gitquarry_core::app::AppContext, me: &User, action: &str, token: &PersonalAccessToken) {
    gitquarry_core::storage::audit::record(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &me.username,
        action,
        token.uid.as_str(),
        Some(format!("token={} owner={}", token.uid, token.owner_uid)),
    )
    .await;
}

/// A token just made, for the one answer that shows its secret.
struct NewToken {
    token: PersonalAccessToken,
    secret: String,
}

impl NewToken {
    fn administers_instance(&self) -> bool {
        self.token
            .api
            .as_ref()
            .is_some_and(|grant| grant.scopes.iter().any(|scope| scope.is_instance_admin()))
    }
}

async fn create_token(
    ctx: &gitquarry_core::app::AppContext,
    headers: &HeaderMap,
    me: &User,
    form: &PatForm,
    locale: Locale,
) -> Result<NewToken, String> {
    let scopes = resolve_scopes(ctx, headers, &form.scopes, locale).await?;
    let lifetime = requested_lifetime(form, ctx.api_limits.max_token_lifetime_days(), locale)?;
    let label = form.label.trim();
    access::validate_pat_label(label).map_err(|_| t::invalid_label(locale, access::MAX_PAT_LABEL_LEN))?;
    let created = if form.kind == "api" {
        let grant = ApiGrant {
            scopes: form.api_scopes(),
            paths: resolve_paths(ctx, headers, &form.paths, locale).await?,
        };
        domain::pat::create_api(ctx, &me.uid, label, scopes, grant, lifetime).await
    } else {
        if !form.paths.trim().is_empty() {
            return Err(t::paths_on_git_token(locale));
        }
        domain::pat::create(ctx, &me.uid, label, scopes, lifetime).await
    };
    match created.map_err(|e| refusal(&e, locale))? {
        Some((token, secret)) => {
            record(ctx, me, "pat.create", &token).await;
            Ok(NewToken { token, secret })
        }
        None => Err(t::try_again(locale)),
    }
}

fn refusal(error: &anyhow::Error, locale: Locale) -> String {
    if let Some(&refused) = error.downcast_ref::<LifetimeError>() {
        return match refused {
            LifetimeError::ZeroDays => t::zero_days(locale),
            LifetimeError::AboveMax { requested, max } => t::above_max(locale, max, requested),
            LifetimeError::ExpiryRequired { max } => t::expiry_required(locale, max),
        };
    }
    match error.downcast_ref::<GrantError>() {
        Some(GrantError::NoRepoScope) => t::no_repo_scope(locale),
        Some(GrantError::NoApiScope) => t::no_api_scope(locale),
        Some(GrantError::NoRepoForScope) => t::no_repo_for_scope(locale),
        Some(GrantError::PathRepoNotNamed) => t::path_repo_not_named(locale),
        Some(&GrantError::PathCount { max }) => t::path_count(locale, max),
        Some(GrantError::RootPath) => t::root_path(locale),
        None => failed(error, locale),
    }
}

/// The lifetime the create form asks for. A number in `expires_days` wins
/// over the `lifetime` choice, since a browser keeps the preselected choice
/// when only the number was filled in; with neither, the default applies.
/// The operator maximum is enforced by `domain::pat`, not here.
fn requested_lifetime(form: &PatForm, max: Option<u32>, locale: Locale) -> Result<Lifetime, String> {
    let days = |raw: &str| {
        raw.parse()
            .map(Lifetime::Days)
            .map_err(|_| t::invalid_days(locale, raw))
    };
    match (form.lifetime.as_str(), form.expires_days.trim()) {
        (_, typed) if !typed.is_empty() => days(typed),
        ("", _) => Ok(Lifetime::Default),
        ("custom", _) => Err(t::enter_days(locale)),
        ("never", _) => Ok(Lifetime::NoExpiry),
        ("max", _) => max.map(Lifetime::Days).ok_or_else(|| t::no_maximum(locale)),
        (preset, _) => days(preset),
    }
}

/// The create form's lifetime choice: 30 and 90 days where the maximum
/// allows them, then the maximum itself or, with none, no expiry, then a
/// custom number of days. The preselected default is an option of its own, sent
/// empty: which default applies depends on the scopes ticked, and an explicit
/// number of days always wins over it.
fn lifetime_field(max: Option<u32>, locale: Locale) -> Html {
    let capped = |days: u32| max.map_or(days, |max| max.min(days));
    let (default, admin) = (capped(DEFAULT_LIFETIME_DAYS), capped(ADMIN_DEFAULT_LIFETIME_DAYS));
    let default_label = if admin < default {
        t::lifetime_default_admin(locale, default, admin)
    } else {
        t::lifetime_default(locale, default)
    };
    let presets = [30, DEFAULT_LIFETIME_DAYS];
    let hint = match max {
        Some(max) => t::lifetime_hint_max(locale, max),
        None => t::lifetime_hint_open(locale),
    };
    html! {
        (field(&t::lifetime_label(locale), Some(&hint), html! {
            select name="lifetime" {
                option value="" selected { (default_label) }
                @for days in presets {
                    @if max.is_none_or(|max| days <= max) {
                        option value=(days) { (t::lifetime_days(locale, days)) }
                    }
                }
                @match max {
                    Some(max) if !presets.contains(&max) => {
                        option value="max" { (t::lifetime_max(locale, max)) }
                    }
                    Some(_) => {}
                    None => { option value="never" { (t::lifetime_no_expiry(locale)) } }
                }
                option value="custom" { (t::lifetime_custom(locale)) }
            }
            " "
            input name="expires_days" type="number" min="1" max=(max.unwrap_or(MAX_LIFETIME_DAYS)) size="6" placeholder=(t::expires_days_placeholder(locale));
        }))
    }
}

/// Both forms below (revoke, create) target this one `#pat-body` wrapper:
/// revoking changes the table, creating adds a row *and* shows the
/// one-time secret banner above it — either way the whole thing has to
/// refresh, not just the form that submitted, same reasoning
/// `render_appearance_page`'s own doc comment gives.
fn render_pat_page(
    tokens: &[PersonalAccessToken],
    repo_names: &HashMap<Uid, String>,
    csrf: &str,
    message: Option<Flash>,
    created: Option<&NewToken>,
    max_lifetime_days: Option<u32>,
    locale: Locale,
) -> Html {
    let action_url = "/_account/pat";
    html! {
      div id="pat-body" {
        (PreEscaped(render_flash(message, locale)))

        @if let Some(new) = created {
            div class="alert alert-warn" { span class="alert-body" { (t::secret_reveal_warning(locale)) } }
            p { pre { (new.secret) } " " (copy_button(&new.secret, locale)) }
            @if new.administers_instance() {
                div class="alert alert-warn" {
                    span class="alert-body" {
                        @match &new.token.expires_at {
                            Some(expires) => { (t::admin_token_expires(locale, expires)) }
                            None => { (t::admin_token_never_expires(locale)) }
                        }
                    }
                }
            }
        }

        (settings_section(&t::tokens_heading(locale), Some(&t::page_intro(locale)), html! {
            table class="list" {
                tr {
                    th { (t::label_column_header(locale)) }
                    th { (t::kind_column_header(locale)) }
                    th { (t::repos_label(locale)) }
                    th { (t::expires_column_header(locale)) }
                    th { (t::last_used_column_header(locale)) }
                    th {}
                }
                @if tokens.is_empty() {
                    tr { td colspan="6" { em { (t::no_tokens_yet_hint(locale)) } } }
                }
                @for token in tokens {
                    tr {
                        td { (token.label) }
                        td {
                            @match &token.api {
                                None => { (t::kind_git(locale)) }
                                Some(grant) => {
                                    (t::kind_api(locale))
                                    @for scope in &grant.scopes { " " code { (scope.as_str()) } }
                                }
                            }
                        }
                        td {
                            @for (i, (repo_uid, perm)) in token.scopes.iter().enumerate() {
                                @if i > 0 { ", " }
                                code { (repo_names.get(repo_uid).map(String::as_str).unwrap_or("?")) ":" (format!("{perm:?}").to_lowercase()) }
                                @if let Some(paths) = token.api.as_ref().and_then(|grant| grant.paths.get(repo_uid)) {
                                    " ("
                                    @for (j, path) in paths.iter().enumerate() {
                                        @if j > 0 { ", " }
                                        code { (path) }
                                    }
                                    ")"
                                }
                            }
                        }
                        td { (token.expires_at.as_deref().unwrap_or("—")) }
                        td { (token.last_used_at.as_deref().unwrap_or("—")) }
                        td {
                            form method="post" action=(&action_url) class="inline-form" data-async data-async-target="#pat-body" data-confirm=(t::revoke_confirm(locale, &token.label)) {
                                (PreEscaped(csrf))
                                input type="hidden" name="pat_action" value="revoke";
                                input type="hidden" name="uid" value=(token.uid.as_str());
                                button type="submit" { (t::revoke_button(locale)) }
                            }
                        }
                    }
                }
            }
        }))

        (settings_section(&t::create_heading(locale), None, html! {
            form method="post" action=(&action_url) class="form-grid pat-form" data-async data-async-target="#pat-body" {
                (PreEscaped(csrf))
                input type="hidden" name="pat_action" value="create";
                (field(&t::label_column_header(locale), Some(&t::label_hint(locale, access::MAX_PAT_LABEL_LEN)), html! {
                    input name="label" size="30" placeholder=(t::label_placeholder(locale));
                }))
                (field(&t::kind_column_header(locale), None, html! {
                    select name="kind" {
                        option value="git" { (t::kind_git(locale)) }
                        option value="api" { (t::kind_api(locale)) }
                    }
                }))
                (field(&t::repos_label(locale), Some(&t::repos_hint(locale)), html! {
                    input name="scopes" size="60" placeholder=(t::repos_placeholder(locale));
                }))
                (field(&t::api_scopes_label(locale), Some(&t::api_scopes_hint(locale)), html! {
                    @for scope in ApiScope::ALL {
                        label { input type="checkbox" name=(scope.as_str()) value="1"; " " code { (scope.as_str()) } } " "
                    }
                }))
                (field(&t::paths_label(locale), Some(&t::paths_hint(locale)), html! {
                    textarea name="paths" rows="3" cols="60" placeholder=(t::paths_placeholder(locale)) {}
                }))
                (lifetime_field(max_lifetime_days, locale))
                p class="alert alert-warn wide admin-scopes-warning" { (t::admin_scopes_warning(locale)) }
                button type="submit" { (t::create_button(locale)) }
            }
        }))
      }
    }
}
