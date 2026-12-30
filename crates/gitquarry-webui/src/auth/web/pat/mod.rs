//! `/_account/pat`: self-service local personal access tokens, made, edited
//! and revoked, either for
//! git-smart-HTTP clone/push or for `/_api/v1` — separate from [`crate::auth::web::security`] (SSH keys/
//! password/2FA) and from federation's own fine-grained tokens at
//! `/_account/tokens` (proxied, needs `[federation]` configured). This page
//! works with core alone: [`gitquarry_core::auth::domain::pat`] never
//! touches `ctx.federation`.
//!
//! No username in the URL: always the logged-in session's own tokens,
//! resolved server-side, same as every other `/_account/*` section — see
//! `crate::webui::account_settings_page`'s own doc comment.
//!
//! [`authorize`] is the page that approves `gq auth login --web`, and
//! [`handover`] what `gq` itself calls.

pub(crate) mod authorize;
mod catalogue;
mod draft;
mod editing;
mod form;
pub(crate) mod handover;
mod places;
mod plan;
mod presets;
mod repos;
mod summary;
mod view;

use super::reauth::{Means, Unconfirmed};
use super::{login, reauth};
use crate::webui::repo::can_list_repo;
use crate::webui::{
    AppError, Flash, State_, account_settings_page, csrf_field, effective_locale, federation_ui_active,
    layout_for_viewer, pat_js_url, require_csrf, require_login, url_encode,
};
use anyhow::Context;
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, HeaderName};
use axum::response::{Html, IntoResponse, Response};
use editing::{Editing, edit_refusal};
use form::{PatForm, Preview};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::{EditOutcome, EditedBy, Selection, Widening};
use gitquarry_core::auth::entities::{ApiGrant, PersonalAccessToken, User};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::auth::pat as t;
use gitquarry_wire::without_contents;
use maud::html;
use plan::{Plan, plan, refusal};
use presets::Preset;
use std::collections::{BTreeSet, HashMap};
use summary::Summary;
use view::{Maxima, Page};

/// The page with the form [`draft`] kept.
const RESUME_URL: &str = "/_account/pat?resume=1";

#[derive(serde::Deserialize)]
pub(crate) struct PatQuery {
    /// The [`Preset`] to start the form filled in for; an unknown one is
    /// ignored.
    #[serde(default, rename = "use")]
    preset: String,
    /// The uid of the token to open in the edit form.
    #[serde(default)]
    edit: String,
    /// Anything, back from the provider: the form [`draft`] kept.
    #[serde(default)]
    resume: String,
}

pub(crate) async fn handler_pat_get(
    State(ctx): State_,
    Query(query): Query<PatQuery>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let resuming = !query.resume.is_empty();
    let here = if resuming { RESUME_URL } else { "/_account/pat" };
    let user = match require_login(&ctx, &headers, here).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    let locale = effective_locale(&ctx, &headers).await;
    let draft = resuming.then(|| draft::open(&ctx, &headers, &user)).flatten();
    let preset = Preset::find(&query.preset);
    let edit = match &draft {
        Some(form) if form.action == "edit" => form.uid.as_str(),
        Some(_) => "",
        None => query.edit.as_str(),
    };
    let (editing, refused) = match edit {
        "" => (None, None),
        uid => match Editing::open(&ctx, &headers, &user, uid, locale).await {
            Ok(editing) => (Some(editing), None),
            Err(message) => (None, Some(message)),
        },
    };
    let confirmed = t::identity_confirmed(locale);
    let lost = t::draft_lost(locale);
    let message = match (&refused, &draft) {
        (Some(refused), _) => Some(Flash::Err(refused)),
        // Without a recent sign-in the provider's refusal is on the page.
        (None, Some(_)) => login::recently_signed_in_by_oidc(&ctx, &headers).then_some(Flash::Ok(&confirmed)),
        (None, None) => resuming.then_some(Flash::Err(&lost)),
    };
    let preset = preset.filter(|_| editing.is_none() && draft.is_none());
    let form = match draft {
        // An edit whose token can't be opened any more has no form to go in.
        Some(form) => (form.action != "edit" || editing.is_some()).then_some(form),
        None => preset.map(Preset::form),
    };
    let shown = Shown {
        form: form.as_ref(),
        editing: editing.as_ref(),
        preset,
        message,
        created: None,
        summary: &Summary::Empty,
        sign_in: None,
    };
    let content = page(&ctx, &headers, &user, shown, locale).await?;
    let response = whole_page(&ctx, &headers, content, locale).await?;
    if resuming {
        with_cookie(response, draft::forget(&headers), locale)
    } else {
        Ok(response)
    }
}

fn with_cookie(
    mut response: Response,
    (name, value): (HeaderName, String),
    locale: Locale,
) -> Result<Response, AppError> {
    let value = value
        .parse()
        .context(gitquarry_i18n::shared::auth::building_set_cookie(locale))?;
    response.headers_mut().append(name, value);
    Ok(response)
}

/// Where a refused form's owner signs in again, back to the form if it is
/// `kept`.
fn sign_in_url(kept: bool) -> String {
    let back = if kept { RESUME_URL } else { "/_account/pat" };
    format!("/_login_oidc?confirm=1&return_to={}", url_encode(back))
}

/// Why a token wasn't made or edited.
enum Failure {
    Refused(String),
    /// Only for want of who asks for it; the message says how to confirm it.
    Unconfirmed(String),
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Failure::Refused(message)
    }
}

impl Failure {
    /// `asks` words it for an account that types a password or a code.
    fn unconfirmed(why: Unconfirmed, means: Means, asks: fn(Locale) -> String, locale: Locale) -> Self {
        let answerable = matches!(why, Unconfirmed::Asks) && means.any();
        let message = why.message(means, asks, locale);
        if answerable {
            Failure::Unconfirmed(message)
        } else {
            Failure::Refused(message)
        }
    }
}

/// What one answer of the page shows besides what is stored.
struct Shown<'a> {
    /// `None` for a form nobody has typed in: blank, or as `editing` is.
    form: Option<&'a PatForm>,
    /// The token whose edit form takes the place of the create one.
    editing: Option<&'a Editing>,
    preset: Option<Preset>,
    message: Option<Flash<'a>>,
    created: Option<&'a NewToken>,
    summary: &'a Summary,
    /// Where to sign in again through the provider, for a form refused until
    /// then.
    sign_in: Option<String>,
}

async fn page(
    ctx: &AppContext,
    headers: &HeaderMap,
    me: &User,
    mut shown: Shown<'_>,
    locale: Locale,
) -> Result<maud::Html, AppError> {
    let tokens = access::list_tokens_for_owner(ctx.backend().as_ref(), &ctx.cipher, &me.uid).await?;
    let choices = repos::choices(ctx, me).await;
    let means = Means::of(ctx, me).await;
    let untouched = shown.editing.map(Editing::form).unwrap_or_default();
    // An edit form nobody has typed in is already a token, the stored one.
    let opened;
    if let (Some(editing), None, Summary::Empty) = (shown.editing, shown.form, shown.summary) {
        opened = Summary::of_edit(ctx, headers, me, &untouched, editing, means, locale).await;
        shown.summary = &opened;
    }
    let page = Page {
        repo_names: &repo_uid_to_name_map(ctx, headers, &tokens).await,
        place_names: &place_uid_to_name_map(ctx, &tokens).await,
        tokens: &tokens,
        form: shown.form.unwrap_or(&untouched),
        choices: &choices,
        means,
        csrf: &csrf_field(headers),
        maxima: Maxima::of(ctx),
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

/// What each namespace `tokens` name is called, leaving out those that give
/// their owner's token nothing any more. Fails to the uid unnamed, logged.
async fn place_uid_to_name_map(ctx: &AppContext, tokens: &[PersonalAccessToken]) -> HashMap<Uid, String> {
    let mut map = HashMap::new();
    for token in tokens {
        for place in token.namespaces.keys() {
            match domain::pat::place_name(ctx, token, place).await {
                Ok(Some(name)) => {
                    map.insert(place.clone(), name);
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::error!(target: "gitquarry_webui::pat", error = %without_contents(&error), "couldn't name a token's namespace");
                }
            }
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
    Form(mut form): Form<PatForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, "/_account/pat").await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    form.forget_unknown();
    let locale = effective_locale(&ctx, &headers).await;

    let editing = match form.action.as_str() {
        "edit" => Some(Editing::open(&ctx, &headers, &me, &form.uid, locale).await),
        _ => None,
    };

    if let Some(preview) = form.preview() {
        let means = Means::of(&ctx, &me).await;
        let summary = match &editing {
            None => Summary::of(&ctx, &headers, &me, &form, means, locale).await,
            Some(Ok(editing)) => Summary::of_edit(&ctx, &headers, &me, &form, editing, means, locale).await,
            Some(Err(message)) => Summary::Refused(message.clone()),
        };
        if preview == Preview::Summary {
            return Ok(Html(summary.render(locale).into_string()).into_response());
        }
        let shown = Shown {
            form: Some(&form),
            editing: open_in(&editing),
            preset: None,
            message: summary.refusal().map(Flash::Err),
            created: None,
            summary: &summary,
            sign_in: None,
        };
        let content = page(&ctx, &headers, &me, shown, locale).await?;
        return answer(&ctx, &headers, content, locale).await;
    }

    let mut created = None;
    let outcome = match form.action.as_str() {
        "edit" => match &editing {
            Some(Ok(editing)) => edit_token(&ctx, &headers, &me, &form, editing, locale).await,
            Some(Err(message)) => Err(message.clone().into()),
            None => Err(t::edit_gone(locale).into()),
        },
        "create" => create_token(&ctx, &headers, &me, &form, locale).await.map(|new| {
            created = Some(new);
            t::token_created(locale)
        }),
        "revoke" => revoke_token(&ctx, &me, &form.uid, locale).await.map_err(Failure::from),
        other => Err(gitquarry_i18n::shared::unknown_action(locale, other).into()),
    };

    let mut sign_in = None;
    let mut kept = None;
    let outcome = match outcome {
        Err(Failure::Unconfirmed(mut message)) => {
            if Means::of(&ctx, &me).await.oidc {
                kept = draft::keep(&ctx, &headers, &me, &form)?;
                if kept.is_none() {
                    message = t::draft_too_long(locale);
                }
                sign_in = Some(sign_in_url(kept.is_some()));
            }
            Err(message)
        }
        Err(Failure::Refused(message)) => Err(message),
        Ok(message) => Ok(message),
    };

    let editing = open_in(&editing).filter(|_| outcome.is_err());
    let shown = Shown {
        // What was typed stays for as long as it changed nothing. An edit of a
        // token that can't be edited has no form to stay in.
        form: Some(&form).filter(|form| outcome.is_err() && (form.action != "edit" || editing.is_some())),
        editing,
        preset: None,
        message: Some(match &outcome {
            Ok(message) => Flash::Ok(message),
            Err(message) => Flash::Err(message),
        }),
        created: created.as_ref(),
        summary: &Summary::Empty,
        sign_in,
    };
    let content = page(&ctx, &headers, &me, shown, locale).await?;
    let response = answer(&ctx, &headers, content, locale).await?;
    match kept {
        Some(cookie) => with_cookie(response, cookie, locale),
        None => Ok(response),
    }
}

fn open_in(editing: &Option<Result<Editing, String>>) -> Option<&Editing> {
    editing.as_ref().and_then(|opened| opened.as_ref().ok())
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
        domain::pat::record_revoked(ctx, &me.username, token, EditedBy::Session).await;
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

/// A token just made, for the one answer that shows its secret.
struct NewToken {
    token: PersonalAccessToken,
    secret: String,
}

impl NewToken {
    fn administers_instance(&self) -> bool {
        self.token.api.as_ref().is_some_and(ApiGrant::administers_instance)
    }
}

async fn create_token(
    ctx: &AppContext,
    headers: &HeaderMap,
    me: &User,
    form: &PatForm,
    locale: Locale,
) -> Result<NewToken, Failure> {
    let Plan { grant, lifetime } = plan(ctx, headers, me, form, locale).await?;
    let label = form.label.trim();
    access::validate_pat_label(label).map_err(|_| t::invalid_label(locale, access::MAX_PAT_LABEL_LEN))?;
    let means = Means::of(ctx, me).await;
    let (by, confirmed) = reauth::confirm_identity(ctx, headers, me, means, form.reauth.trim(), locale)
        .await
        .map_err(|why| Failure::unconfirmed(why, means, t::create_asks_identity, locale))?;
    let selection = Selection {
        repos: grant.repos,
        namespaces: grant.namespaces,
    };
    let created = domain::pat::create_over(ctx, &me.uid, label, selection, grant.api, lifetime).await;
    confirmed
        .give_back_if(ctx, domain::pat::created_nothing(&created))
        .await;
    match created.map_err(|e| refusal(&e, locale))? {
        Some((token, secret)) => {
            domain::pat::record_created(ctx, &me.username, &token, by).await;
            Ok(NewToken { token, secret })
        }
        None => Err(t::try_again(locale).into()),
    }
}

/// Whether the edit widens the token is for [`domain::pat::edit`] to say, about
/// the token as it is stored when the edit is written: only then is an identity
/// asked for, and a form opened before somebody narrowed the token can't undo
/// that without one.
async fn edit_token(
    ctx: &AppContext,
    headers: &HeaderMap,
    me: &User,
    form: &PatForm,
    editing: &Editing,
    locale: Locale,
) -> Result<String, Failure> {
    let (change, _asked) = editing.change(ctx, headers, me, form, locale).await?;
    let uid = editing.token.uid.as_str();
    let mut by = EditedBy::Session;
    let mut outcome = domain::pat::edit(ctx, &me.uid, uid, &change, Widening::Refused)
        .await
        .map_err(|e| failed(&e, locale))?;
    if matches!(outcome, EditOutcome::Widens(_)) {
        let means = Means::of(ctx, me).await;
        let (confirmed_by, confirmed) = reauth::confirm_identity(ctx, headers, me, means, form.reauth.trim(), locale)
            .await
            .map_err(|why| Failure::unconfirmed(why, means, t::edit_asks_identity, locale))?;
        // An error leaves the code spent: the edit may have been stored.
        let (ended, unwritten) = domain::pat::edit_confirmed(ctx, &me.uid, uid, &change)
            .await
            .map_err(|e| failed(&e, locale))?;
        confirmed.give_back_if(ctx, unwritten).await;
        (by, outcome) = (confirmed_by, ended);
    }
    match outcome {
        EditOutcome::Edited(edited) => {
            if edited.is_change() {
                domain::pat::record_edited(ctx, &me.username, &edited, by).await;
            }
            Ok(t::token_edited(locale))
        }
        EditOutcome::Refused(refused) => Err(edit_refusal(refused, locale).into()),
        EditOutcome::Gone => Err(t::edit_gone(locale).into()),
        EditOutcome::Widens(_) | EditOutcome::Denied(_) | EditOutcome::Conflict => Err(t::try_again(locale).into()),
    }
}
