//! `/_account/pat`: self-service local personal access tokens, either for
//! git-smart-HTTP clone/push or for `/_api/v1` — separate from [`crate::auth::web::security`] (SSH keys/
//! password/2FA) and from federation's own fine-grained tokens at
//! `/_account/tokens` (proxied, needs `[federation]` configured). This page
//! works with core alone: [`gitquarry_core::auth::domain::pat`] never
//! touches `ctx.federation`.
//!
//! No username in the URL: always the logged-in session's own tokens,
//! resolved server-side, same as every other `/_account/*` section — see
//! `crate::webui::account_settings_page`'s own doc comment.

mod form;
mod plan;
mod repos;
mod summary;
mod view;

use super::login;
use crate::webui::repo::can_list_repo;
use crate::webui::{
    AppError, Flash, State_, account_settings_page, csrf_field, effective_locale, federation_ui_active,
    layout_for_viewer, pat_js_url, require_csrf, require_login,
};
use axum::extract::{Form, Query, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Response};
use form::{PatForm, Preset, Preview};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::entities::{PersonalAccessToken, User};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::auth::pat as t;
use gitquarry_wire::without_contents;
use maud::html;
use plan::{plan, refusal};
use std::collections::{BTreeSet, HashMap};
use summary::Summary;
use view::Page;

#[derive(serde::Deserialize)]
pub(crate) struct PatQuery {
    /// The [`Preset`] to start the form filled in for; an unknown one is
    /// ignored.
    #[serde(default, rename = "use")]
    preset: String,
}

pub(crate) async fn handler_pat_get(
    State(ctx): State_,
    Query(query): Query<PatQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let user = match require_login(&ctx, &headers, "/_account/pat").await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    let locale = effective_locale(&ctx, &headers).await;
    let preset = Preset::find(&query.preset);
    let shown = Shown {
        form: &preset.map(Preset::form).unwrap_or_default(),
        preset,
        message: None,
        created: None,
        summary: &Summary::Empty,
    };
    let content = page(&ctx, &headers, &user, shown, locale).await?;
    whole_page(&ctx, &headers, content, locale).await
}

/// What one answer of the page shows besides what is stored.
struct Shown<'a> {
    form: &'a PatForm,
    preset: Option<Preset>,
    message: Option<Flash<'a>>,
    created: Option<&'a NewToken>,
    summary: &'a Summary,
}

async fn page(
    ctx: &AppContext,
    headers: &HeaderMap,
    me: &User,
    shown: Shown<'_>,
    locale: Locale,
) -> Result<maud::Html, AppError> {
    let tokens = access::list_tokens_for_owner(ctx.backend().as_ref(), &ctx.cipher, &me.uid).await?;
    let page = Page {
        repo_names: &repo_uid_to_name_map(ctx, headers, &tokens).await,
        tokens: &tokens,
        choices: &repos::choices(ctx, me).await,
        csrf: &csrf_field(headers),
        max_lifetime_days: ctx.api_limits.max_token_lifetime_days(),
        shown,
        locale,
    };
    Ok(page.render())
}

async fn whole_page(
    ctx: &AppContext,
    headers: &HeaderMap,
    content: maud::Html,
    locale: Locale,
) -> Result<Response, AppError> {
    // Outside `#pat-body`: a script inside a swapped fragment never runs, and
    // this one has to outlive the swaps.
    let content = html! {
        (content)
        script src=(pat_js_url()) defer {}
    };
    let topnav = login::topnav(ctx, headers).await;
    let body = account_settings_page("pat", content, federation_ui_active(ctx), locale).into_string();
    Ok(Html(layout_for_viewer(ctx, headers, "pat", "", &body, &topnav, locale).await).into_response())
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
    ctx: &AppContext,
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

/// What the page says for a failure that isn't the user's to read; the cause
/// goes to the log.
fn failed(error: &anyhow::Error, locale: Locale) -> String {
    tracing::error!(target: "gitquarry_webui::pat", error = %without_contents(error), "a token request failed");
    gitquarry_i18n::shared::internal_error(locale)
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

    if let Some(preview) = form.preview() {
        let summary = Summary::of(&ctx, &headers, &me, &form, locale).await;
        if preview == Preview::Summary {
            return Ok(Html(summary.render(locale).into_string()).into_response());
        }
        let shown = Shown {
            form: &form,
            preset: None,
            message: summary.refusal().map(Flash::Err),
            created: None,
            summary: &summary,
        };
        let content = page(&ctx, &headers, &me, shown, locale).await?;
        return answer(&ctx, &headers, content, locale).await;
    }

    let mut created = None;
    let outcome = match form.action.as_str() {
        "create" => create_token(&ctx, &headers, &me, &form, locale).await.map(|new| {
            created = Some(new);
            t::token_created(locale)
        }),
        "revoke" => revoke_token(&ctx, &me, &form.uid, locale).await,
        other => Err(gitquarry_i18n::shared::unknown_action(locale, other)),
    };

    let blank = PatForm::default();
    let shown = Shown {
        // What was typed stays for as long as it made no token.
        form: if outcome.is_ok() { &blank } else { &form },
        preset: None,
        message: Some(match &outcome {
            Ok(message) => Flash::Ok(message),
            Err(message) => Flash::Err(message),
        }),
        created: created.as_ref(),
        summary: &Summary::Empty,
    };
    let content = page(&ctx, &headers, &me, shown, locale).await?;
    answer(&ctx, &headers, content, locale).await
}

/// `content` alone for a `data-async` submit, and as a page of its own
/// otherwise.
async fn answer(
    ctx: &AppContext,
    headers: &HeaderMap,
    content: maud::Html,
    locale: Locale,
) -> Result<Response, AppError> {
    // Async (`data-async-target="#pat-body"`, see `crate::webui::ASYNC_HEADER`'s
    // own doc comment) — a created token's one-time secret still shows up
    // fine in the swapped fragment, it just never triggers a real page
    // navigation `create`/`revoke` can leave an F5 warning about.
    if headers.contains_key(crate::webui::ASYNC_HEADER) {
        return Ok(Html(content.into_string()).into_response());
    }
    whole_page(ctx, headers, content, locale).await
}

/// A failed [`domain::pat::revoke`] leaves the token either still live or
/// gone with an archived copy behind, and the user has to know which.
async fn revoke_token(ctx: &AppContext, me: &User, uid: &str, locale: Locale) -> Result<String, String> {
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
async fn record(ctx: &AppContext, me: &User, action: &str, token: &PersonalAccessToken) {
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
    ctx: &AppContext,
    headers: &HeaderMap,
    me: &User,
    form: &PatForm,
    locale: Locale,
) -> Result<NewToken, String> {
    let plan = plan(ctx, headers, form, locale).await?;
    let label = form.label.trim();
    access::validate_pat_label(label).map_err(|_| t::invalid_label(locale, access::MAX_PAT_LABEL_LEN))?;
    let created = match plan.api {
        Some(grant) => domain::pat::create_api(ctx, &me.uid, label, plan.repos, grant, plan.lifetime).await,
        None => domain::pat::create(ctx, &me.uid, label, plan.repos, plan.lifetime).await,
    };
    match created.map_err(|e| refusal(&e, locale))? {
        Some((token, secret)) => {
            record(ctx, me, "pat.create", &token).await;
            Ok(NewToken { token, secret })
        }
        None => Err(t::try_again(locale)),
    }
}
