//! `/_account/pat/authorize`: where an account's owner approves a login of
//! `gq auth login --web` ([`gitquarry_core::auth::gq_login`]).
//!
//! What `gq` asked for only fills in the form. The token is what its owner sends
//! back, held to what any token of theirs is, and approving it takes the
//! confirmation `gq` shows and the same proof of identity as making one.

use super::form::{AUTO, CREATE_AT, LISTED, PACKAGES_AT, PLACE_ACCESS, PatForm, Preview, REPO_ACCESS};
use super::plan::{Plan, plan};
use super::presets::Preset;
use super::summary::Summary;
use super::view::{Asking, Maxima, Page, ended};
use super::{Failure, Shown, answer, draft, repos, whole_page, with_cookie};
use crate::auth::web::login;
use crate::auth::web::reauth::{self, Means};
use crate::webui::{AppError, Flash, State_, csrf_field, effective_locale, require_csrf, require_login, url_encode};
use axum::extract::{Form, Query, State};
use axum::http::{Extensions, HeaderMap};
use axum::response::{Html, IntoResponse, Response};
use gitquarry_core::api::limits;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::Selection;
use gitquarry_core::auth::entities::User;
use gitquarry_core::auth::gq_login::{Approval, Refused, Request, Waiting};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::auth::{gq_login as g, pat as t};
use gitquarry_i18n::web::chrome;
use std::collections::HashMap;

pub(super) const URL: &str = "/_account/pat/authorize";
/// The `pat_action`s of the page's two forms.
pub(super) const APPROVE: &str = "approve";
pub(super) const DENY: &str = "deny";

#[derive(serde::Deserialize)]
pub(crate) struct AuthorizeQuery {
    #[serde(default)]
    code: String,
    /// Anything, back from the provider: the form [`draft`] kept.
    #[serde(default)]
    resume: String,
}

#[derive(serde::Deserialize)]
pub(crate) struct AuthorizeForm {
    #[serde(default)]
    code: String,
    /// What `gq` shows in the terminal. Not kept in the [`draft`].
    #[serde(default)]
    confirmation: String,
    #[serde(flatten)]
    token: PatForm,
}

/// The page of one login, `resuming` with what was typed on it.
fn page_url(code: &str, resuming: bool) -> String {
    let resume = if resuming { "&resume=1" } else { "" };
    format!("{URL}?code={}{resume}", url_encode(code))
}

pub(crate) async fn handler_authorize_get(
    State(ctx): State_,
    Query(query): Query<AuthorizeQuery>,
    headers: HeaderMap,
    extensions: Extensions,
) -> Result<Response, AppError> {
    let resuming = !query.resume.is_empty();
    let me = match require_login(&ctx, &headers, &page_url(&query.code, resuming)).await {
        Ok(user) => user,
        Err(resp) => return Ok(*resp),
    };
    let locale = effective_locale(&ctx, &headers).await;
    let waiting = match ctx.gq_logins.look_up(&me.uid, &query.code) {
        Ok(waiting) => waiting,
        Err(refused) => {
            let content = ended(Flash::Err(&refusal(refused, locale)), locale);
            return whole_page(&ctx, &headers, content, locale).await;
        }
    };
    let kept = resuming.then(|| draft::open(&ctx, &headers, &me)).flatten();
    let kept = kept.filter(|form| form.action == APPROVE);
    let (confirmed, lost) = (t::identity_confirmed(locale), t::draft_lost(locale));
    let message = match &kept {
        // Without a recent sign-in the provider's refusal is on the page.
        Some(_) => login::recently_signed_in_by_oidc(&ctx, &headers).then_some(Flash::Ok(&confirmed)),
        None => resuming.then_some(Flash::Err(&lost)),
    };
    let mut form = kept.unwrap_or_else(|| asked_form(&waiting.request));
    form.set_kind(true);
    let summary = Summary::of(&ctx, &headers, &me, &form, Means::of(&ctx, &me).await, locale).await;
    let shows = Shows {
        waiting: &waiting,
        form: &form,
        message,
        summary: &summary,
        sign_in: None,
        address: &limits::client(&ctx, &headers, &extensions),
    };
    let content = page(&ctx, &headers, &me, shows, locale).await;
    let response = whole_page(&ctx, &headers, content, locale).await?;
    if resuming {
        with_cookie(response, draft::forget(&headers), locale)
    } else {
        Ok(response)
    }
}

/// The create form for what `gq` asked. A use that creates or publishes holds
/// that over the groups; any other reaches their repos.
fn asked_form(request: &Request) -> PatForm {
    let asked = request.token_use;
    let mut form = Preset::find(asked.name).map(Preset::form).unwrap_or_default();
    form.action = APPROVE.to_string();
    form.label = match &request.device {
        Some(device) => format!("gq on {device}"),
        None => "gq".to_string(),
    };
    for repo in &request.repos {
        form.set(REPO_ACCESS, repo, AUTO);
    }
    let (prefix, value) = if asked.permissions.contains(&"repo:create") {
        (CREATE_AT, "1")
    } else if asked.permissions.contains(&"packages:write") {
        (PACKAGES_AT, "1")
    } else {
        (PLACE_ACCESS, AUTO)
    };
    for group in &request.groups {
        form.set(prefix, group, value);
    }
    if !request.groups.is_empty() {
        match prefix {
            CREATE_AT => form.create_in = LISTED.to_string(),
            PACKAGES_AT => form.packages_in = LISTED.to_string(),
            _ => {}
        }
    }
    form
}

/// What one answer of the page shows.
struct Shows<'a> {
    waiting: &'a Waiting,
    form: &'a PatForm,
    message: Option<Flash<'a>>,
    summary: &'a Summary,
    /// As [`Shown::sign_in`].
    sign_in: Option<String>,
    /// Where the browser is.
    address: &'a str,
}

async fn page(ctx: &AppContext, headers: &HeaderMap, me: &User, shows: Shows<'_>, locale: Locale) -> maud::Html {
    let Shows { waiting, form, .. } = shows;
    let page = Page {
        tokens: &[],
        repo_names: &HashMap::new(),
        place_names: &HashMap::new(),
        form,
        choices: &repos::choices(ctx, me).await,
        means: Means::of(ctx, me).await,
        csrf: &csrf_field(headers),
        maxima: Maxima::of(ctx),
        shown: Shown {
            form: Some(form),
            editing: None,
            preset: Preset::find(waiting.request.token_use.name),
            message: shows.message,
            created: None,
            summary: shows.summary,
            sign_in: shows.sign_in,
        },
        locale,
    };
    page.authorize(&Asking {
        waiting,
        address: shows.address,
    })
}

pub(crate) async fn handler_authorize_post(
    State(ctx): State_,
    headers: HeaderMap,
    extensions: Extensions,
    Form(form): Form<AuthorizeForm>,
) -> Result<Response, AppError> {
    let AuthorizeForm {
        code,
        confirmation,
        mut token,
    } = form;
    let me = match require_login(&ctx, &headers, &page_url(&code, false)).await {
        Ok(user) => user,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &token.csrf)?;
    token.forget_unknown();
    // `gq` takes no other, whatever was posted.
    token.set_kind(true);
    let locale = effective_locale(&ctx, &headers).await;
    let preview = token.preview();
    if preview == Some(Preview::Summary) {
        let means = Means::of(&ctx, &me).await;
        let summary = Summary::of(&ctx, &headers, &me, &token, means, locale).await;
        return Ok(Html(summary.render(locale).into_string()).into_response());
    }
    let waiting = match ctx.gq_logins.look_up(&me.uid, &code) {
        Ok(waiting) => waiting,
        Err(refused) => {
            let content = ended(Flash::Err(&refusal(refused, locale)), locale);
            return answer(&ctx, &headers, content, locale).await;
        }
    };

    let outcome = match token.action.as_str() {
        _ if preview.is_some() => None,
        APPROVE => Some(approve(&ctx, &headers, &me, &code, &confirmation, &token, locale).await),
        DENY if ctx.gq_logins.deny(&code) => Some(Ok(g::denied(locale))),
        DENY => Some(Err(NotApproved::Ended(g::gone(locale)))),
        other => Some(Err(NotApproved::from(gitquarry_i18n::shared::unknown_action(
            locale, other,
        )))),
    };

    let mut sign_in = None;
    let mut kept = None;
    let message = match outcome {
        None => None,
        Some(Ok(done)) => return answer(&ctx, &headers, ended(Flash::Ok(&done), locale), locale).await,
        Some(Err(NotApproved::Ended(why))) => {
            return answer(&ctx, &headers, ended(Flash::Err(&why), locale), locale).await;
        }
        Some(Err(NotApproved::Failed(Failure::Refused(message)))) => Some(message),
        Some(Err(NotApproved::Failed(Failure::Unconfirmed(mut message)))) => {
            if Means::of(&ctx, &me).await.oidc {
                kept = draft::keep(&ctx, &headers, &me, &token)?;
                if kept.is_none() {
                    message = t::draft_too_long(locale);
                }
                let back = page_url(&code, kept.is_some());
                sign_in = Some(format!("/_login_oidc?confirm=1&return_to={}", url_encode(&back)));
            }
            Some(message)
        }
    };
    let summary = Summary::of(&ctx, &headers, &me, &token, Means::of(&ctx, &me).await, locale).await;
    let message = message.as_deref().or_else(|| summary.refusal()).map(Flash::Err);
    let shows = Shows {
        waiting: &waiting,
        form: &token,
        message,
        summary: &summary,
        sign_in,
        address: &limits::client(&ctx, &headers, &extensions),
    };
    let content = page(&ctx, &headers, &me, shows, locale).await;
    let response = answer(&ctx, &headers, content, locale).await?;
    match kept {
        Some(cookie) => with_cookie(response, cookie, locale),
        None => Ok(response),
    }
}

enum NotApproved {
    /// There is nothing left to approve.
    Ended(String),
    Failed(Failure),
}

impl From<String> for NotApproved {
    fn from(message: String) -> Self {
        NotApproved::Failed(message.into())
    }
}

/// The identity goes last, since asking for it can spend a 2FA code.
async fn approve(
    ctx: &AppContext,
    headers: &HeaderMap,
    me: &User,
    code: &str,
    confirmation: &str,
    form: &PatForm,
    locale: Locale,
) -> Result<String, NotApproved> {
    let Plan { grant, lifetime } = plan(ctx, headers, me, form, locale).await?;
    let label = form.label.trim();
    access::validate_pat_label(label).map_err(|_| t::invalid_label(locale, access::MAX_PAT_LABEL_LEN))?;
    let api = grant.api.ok_or_else(|| t::no_api_scope(locale))?;
    ctx.gq_logins.confirm(code, confirmation).map_err(|refused| {
        let message = refusal(refused, locale);
        match refused {
            Refused::Gone => NotApproved::Ended(message),
            Refused::WrongConfirmation | Refused::TooMany { .. } => message.into(),
        }
    })?;
    let means = Means::of(ctx, me).await;
    let (by, confirmed) = reauth::confirm_identity(ctx, headers, me, means, form.reauth.trim(), locale)
        .await
        .map_err(|why| NotApproved::Failed(Failure::unconfirmed(why, means, g::asks_identity, locale)))?;
    let approval = Approval {
        owner: me.uid.clone(),
        session_epoch: me.session_epoch,
        label: label.to_string(),
        selection: Selection {
            repos: grant.repos,
            namespaces: grant.namespaces,
        },
        api,
        lifetime,
        by,
    };
    if ctx.gq_logins.approve(code, approval) {
        return Ok(g::approved(locale, label));
    }
    // It expired, or somebody answered it, while this was being checked.
    confirmed.give_back(ctx).await;
    Err(NotApproved::Ended(g::gone(locale)))
}

fn refusal(refused: Refused, locale: Locale) -> String {
    match refused {
        Refused::Gone => g::gone(locale),
        Refused::WrongConfirmation => g::wrong_confirmation(locale),
        Refused::TooMany { .. } => chrome::too_many_requests(locale),
    }
}
