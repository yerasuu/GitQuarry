//! `/_account/security`: how whoever is logged in *signs in* — password,
//! two-factor, and the recovery codes that get past a lost authenticator.
//! Nothing else: keys moved to [`super::keys`] (they authenticate a push or
//! vouch for a commit, they are not a login), email addresses to
//! [`super::avatar`]'s profile section (an address is an identity, not a
//! credential), and display defaults were already at
//! [`super::appearance`]. [`super::users`] is the admin-only equivalent
//! that can edit *any* account's.
//!
//! No username in the URL — always the logged-in session's own account,
//! resolved server-side via [`login::current_user`], same as every other
//! `/_account/*` section (see `crate::webui::account_settings_page`'s own
//! doc comment). `is_admin` isn't editable here: it stays an admin-only
//! grant, same as always.

use super::{login, passkey, reauth};
use crate::webui::PreEscaped;
use crate::webui::{
    AppError, Flash, State_, account_settings_page, csrf_field, effective_locale, federation_ui_active, field,
    layout_for_viewer, non_empty, render_flash, require_csrf, require_login, secret_block, secret_field,
    settings_section,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use gitquarry_auth_crypto::totp;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::entities::User;
use gitquarry_core::crypto::CompressionStrategy;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::uid::Uid;
use maud::{Html, html};
use serde::{Deserialize, Serialize};

const SECURITY_URL: &str = "/_account/security";
/// The AAD an [`Enrolment`] is sealed under.
const ENROLMENT: &str = "totp-enrolment";
/// Long enough to install an authenticator app halfway through.
const ENROLMENT_TTL_SECS: i64 = 900;

/// What a confirmed start of 2FA leaves in the page for its confirm step to
/// hand back. A pending secret in the store is no proof that its enrolment was
/// started by the account's owner: a release before this check stored one for
/// whoever held the session.
#[derive(Serialize, Deserialize)]
struct Enrolment {
    uid: Uid,
    /// Digest of the session cookie it was started under.
    session: String,
    secret: String,
    exp: u64,
}

/// An enrolment waiting for its first code.
struct Pending {
    secret: String,
    /// Its [`Enrolment`], sealed.
    ticket: String,
}

impl Pending {
    fn start(ctx: &AppContext, headers: &HeaderMap, me: &User, secret: String) -> anyhow::Result<Self> {
        let enrolment = Enrolment {
            uid: me.uid.clone(),
            session: passkey::session_digest(headers).unwrap_or_default(),
            secret,
            exp: login::deadline(ENROLMENT_TTL_SECS),
        };
        let sealed = ctx
            .cipher
            .seal(ENROLMENT, &serde_json::to_vec(&enrolment)?, CompressionStrategy::None)?;
        Ok(Pending {
            secret: enrolment.secret,
            ticket: B64.encode(sealed),
        })
    }

    /// The enrolment `ticket` started, if it was in this session, not too long
    /// ago, and is still the one stored for `me`.
    fn resume(ctx: &AppContext, headers: &HeaderMap, me: &User, ticket: &str) -> Option<Self> {
        let sealed = B64.decode(ticket).ok()?;
        let plain = ctx.cipher.open(ENROLMENT, &sealed).ok()?;
        let enrolment: Enrolment = serde_json::from_slice(&plain).ok()?;
        let live = enrolment.uid == me.uid
            && Some(&enrolment.session) == passkey::session_digest(headers).as_ref()
            && me.totp_secret.as_ref() == Some(&enrolment.secret)
            && !login::expired(enrolment.exp);
        live.then(|| Pending {
            secret: enrolment.secret,
            ticket: ticket.to_string(),
        })
    }
}

pub(crate) async fn handler_security_get(State(ctx): State_, headers: HeaderMap) -> Result<Response, AppError> {
    let user = match require_login(&ctx, &headers, SECURITY_URL).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    let topnav = login::topnav(&ctx, &headers).await;
    let locale = effective_locale(&ctx, &headers).await;
    let csrf = csrf_field(&headers);
    let passkeys = passkey::render_section(&ctx, &headers, &user, &csrf, locale).await?;
    let fixed = Fixed {
        csrf: &csrf,
        passkeys: &passkeys,
        confirm: &reauth::Control::of(&ctx, &headers, &user, SECURITY_URL).await,
    };
    let content = render_security_page(&user, fixed, None, None, None, locale);
    let body = account_settings_page("security", content, federation_ui_active(&ctx), locale).into_string();
    Ok(
        axum::response::Html(layout_for_viewer(&ctx, &headers, "security", "", &body, &topnav, locale).await)
            .into_response(),
    )
}

#[derive(serde::Deserialize)]
pub(crate) struct SecurityForm {
    /// Wire name `security_action`, not `action`: `remove_pubkey`/
    /// `remove_gpg_key` are `data-async` -- `HTMLFormElement` is
    /// `[OverrideBuiltins]`, so a control literally named `action` shadows
    /// the form's own `.action` IDL property, and `style/app.js`'s
    /// `fetchFragment(form.action, ...)` got the `<input>` element instead
    /// of the URL, 404-ing. Every form on this page shares this one
    /// struct/field, so the rename applies even to the plain ones too.
    #[serde(rename = "security_action")]
    action: String,
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    password: String,
    /// Second copy of `password`, typed again. A password field shows
    /// nothing back, so without this a typo silently becomes the new
    /// password — and for an account with no other way in (no SSH key, no
    /// OIDC) that is a lockout with no recovery path.
    #[serde(default)]
    password_confirm: String,
    #[serde(default)]
    totp_code: String,
    /// What [`reauth::confirm_credential_change`] checks. Separate from
    /// `password` (the *new* one being set) and from `totp_code` (which the
    /// forms of an active 2FA use for the same).
    #[serde(default)]
    reauth: String,
    /// The [`Enrolment`] that `confirm_totp` finishes.
    #[serde(default)]
    enrolment: String,
}

pub(crate) async fn handler_security_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<SecurityForm>,
) -> Result<Response, AppError> {
    let me = match require_login(&ctx, &headers, SECURITY_URL).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let topnav = login::topnav(&ctx, &headers).await;
    let csrf = csrf_field(&headers);
    // Nothing below touches passkeys, so the section rendered up front is
    // still current for every re-render of this page.
    let passkeys = passkey::render_section(&ctx, &headers, &me, &csrf, locale).await?;

    // Every action here is scoped to `me.username` (never a form-submitted
    // one, see this module's own doc comment) — same domain::user functions
    // `/_users`' admin actions call, just always targeting the caller's own
    // account.
    //
    let fixed = Fixed {
        csrf: &csrf,
        passkeys: &passkeys,
        confirm: &reauth::Control::of(&ctx, &headers, &me, SECURITY_URL).await,
    };

    // A rejected action (wrong re-auth password/code, invalid pubkey, weak
    // password, ...) re-renders this same page with `Flash::Err` right here,
    // the same way a successful one re-renders it with `Flash::Ok` below —
    // losing the whole page (SSH keys, TOTP state, everything) to a separate
    // generic error page over one bad field would be a much worse outcome
    // than just showing the error where the user can retry.
    macro_rules! fail {
        ($msg:expr) => {
            fail!($msg, None)
        };
        ($msg:expr, $pending:expr) => {{
            let content = render_security_page(&me, fixed, Some(Flash::Err(&$msg)), $pending, None, locale);
            if headers.contains_key(crate::webui::ASYNC_HEADER) {
                return Ok(axum::response::Html(content.into_string()).into_response());
            }
            return Ok(axum::response::Html(
                layout_for_viewer(
                    &ctx,
                    &headers,
                    "security",
                    "",
                    &account_settings_page("security", content, federation_ui_active(&ctx), locale).into_string(),
                    &topnav,
                    locale,
                )
                .await,
            )
            .into_response());
        }};
    }

    // Ends this very session too, so there's no page left to re-render:
    // straight to the login page.
    if form.action == "revoke_sessions" {
        if let Err(e) = domain::user::revoke_sessions(&ctx, &me.username, locale).await {
            fail!(e.to_string());
        }
        super::record_own_change(&ctx, &me.username, "user.revoke_sessions", None).await;
        return Ok(axum::response::Redirect::to("/_login").into_response());
    }

    let mut pending = None;
    let mut revealed_recovery_codes = None;
    let cas = match form.action.as_str() {
        "set_password" => {
            if form.password != form.password_confirm {
                fail!(gitquarry_i18n::web::auth::security::password_mismatch(locale));
            }
            let confirmed = match reauth::confirm_credential_change(&ctx, &headers, &me, &form.reauth, locale).await {
                Ok(confirmed) => confirmed,
                Err(e) => fail!(e),
            };
            let password = non_empty(form.password.clone());
            let set = domain::user::set_password(&ctx, &me.username, password.as_deref(), locale).await;
            confirmed.give_back_on_conflict(&ctx, &set).await;
            match set {
                Ok(cas) => cas,
                Err(e) => fail!(e.to_string()),
            }
        }
        "enable_totp" => {
            let confirmed = match reauth::confirm_credential_change(&ctx, &headers, &me, &form.reauth, locale).await {
                Ok(confirmed) => confirmed,
                Err(e) => fail!(e),
            };
            let enabled = domain::user::enable_totp(&ctx, &me.username, locale).await;
            confirmed
                .give_back_if(&ctx, matches!(enabled, Ok((Cas::Conflict, _))))
                .await;
            match enabled {
                Ok((cas, secret)) => {
                    if cas == Cas::Ok {
                        pending = Some(Pending::start(&ctx, &headers, &me, secret)?);
                    }
                    cas
                }
                Err(e) => fail!(e.to_string()),
            }
        }
        "confirm_totp" => {
            let Some(resumed) = Pending::resume(&ctx, &headers, &me, &form.enrolment) else {
                fail!(gitquarry_i18n::web::auth::security::enrolment_lost(locale));
            };
            match domain::user::confirm_totp(&ctx, &me.username, form.totp_code.trim(), locale).await {
                Ok((cas, codes)) => {
                    revealed_recovery_codes = Some(codes);
                    cas
                }
                Err(e) => fail!(e.to_string(), Some(&resumed)),
            }
        }
        "disable_totp" => {
            let confirmed = match reauth::confirm_credential_change(&ctx, &headers, &me, &form.totp_code, locale).await
            {
                Ok(confirmed) => confirmed,
                Err(e) => fail!(e),
            };
            let disabled = domain::user::disable_totp(&ctx, &me.username, locale).await;
            confirmed.give_back_on_conflict(&ctx, &disabled).await;
            match disabled {
                Ok(cas) => cas,
                Err(e) => fail!(e.to_string()),
            }
        }
        "regenerate_recovery_codes" => {
            let confirmed = match reauth::confirm_credential_change(&ctx, &headers, &me, &form.totp_code, locale).await
            {
                Ok(confirmed) => confirmed,
                Err(e) => fail!(e),
            };
            let regenerated = domain::user::regenerate_recovery_codes(&ctx, &me.username, locale).await;
            confirmed
                .give_back_if(&ctx, matches!(regenerated, Ok((Cas::Conflict, _))))
                .await;
            match regenerated {
                Ok((cas, codes)) => {
                    revealed_recovery_codes = Some(codes);
                    cas
                }
                Err(e) => fail!(e.to_string()),
            }
        }
        other => fail!(gitquarry_i18n::shared::unknown_action(locale, other)),
    };
    if cas == Cas::Ok {
        super::record_own_change(&ctx, &me.username, &format!("user.{}", form.action), None).await;
    }
    let cas_conflict_msg = gitquarry_i18n::shared::cas_conflict(locale);
    let saved_msg = gitquarry_i18n::shared::saved(locale);
    let flash = match cas {
        Cas::Ok => Flash::Ok(&saved_msg),
        Cas::Conflict => Flash::Err(&cas_conflict_msg),
    };
    // Re-fetch: the actions above already wrote the change, but this
    // handler still needs the full, current `User` record to render below.
    let (Some(me), _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, &me.username).await? else {
        return Err(AppError::forbidden(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::auth::account_no_longer_exists(locale)
        )));
    };
    let content = render_security_page(
        &me,
        fixed,
        Some(flash),
        pending.as_ref(),
        revealed_recovery_codes.as_deref(),
        locale,
    );
    // Async (`data-async-target="#security-body"`, see `crate::webui::ASYNC_HEADER`'s
    // own doc comment) — a revealed TOTP secret/QR or recovery-code set
    // still shows up fine in the swapped fragment, it just never triggers
    // a real page navigation for an F5 to later warn about resubmitting.
    if headers.contains_key(crate::webui::ASYNC_HEADER) {
        return Ok(axum::response::Html(content.into_string()).into_response());
    }
    let body = account_settings_page("security", content, federation_ui_active(&ctx), locale).into_string();
    Ok(
        axum::response::Html(layout_for_viewer(&ctx, &headers, "security", "", &body, &topnav, locale).await)
            .into_response(),
    )
}

/// What every render of the page shows the same, whatever was submitted.
#[derive(Clone, Copy)]
struct Fixed<'a> {
    csrf: &'a str,
    passkeys: &'a Html,
    confirm: &'a reauth::Control,
}

/// All 5 forms below (only 1-3 render at once, depending on 2FA state)
/// target this one `#security-body` — every action can reveal something
/// only the *next* render shows (a TOTP secret + QR, a set of recovery
/// codes) or change which of the three 2FA forms even exists, so a submit
/// has to refresh the whole wrapper, not just the form that fired it. Same
/// reasoning `render_appearance_page`'s own doc comment gives.
fn render_security_page(
    user: &User,
    fixed: Fixed<'_>,
    message: Option<Flash>,
    pending: Option<&Pending>,
    revealed_recovery_codes: Option<&[String]>,
    locale: gitquarry_i18n::Locale,
) -> Html {
    use gitquarry_i18n::web::auth::security as t;
    let action_url = SECURITY_URL;
    let Fixed {
        csrf,
        passkeys,
        confirm,
    } = fixed;
    let has_password = user.password_hash.is_some();
    html! {
      div id="security-body" {
        p class="muted" {
            (t::logged_in_as(locale)) strong { (user.username) }
            @if let Some(email) = &user.email {
                " " (format!("<{email}>"))
            }
            @if user.is_admin {
                " · " span class="badge accent" { (t::admin_badge(locale)) }
            }
            (t::managed_elsewhere_prefix(locale)) code { "admin" } (t::managed_elsewhere_suffix(locale))
            a href="/_users" { "/_users" }
            (t::own_keys_and_password_suffix(locale))
        }
        (PreEscaped(render_flash(message, locale)))

        (settings_section(&t::password_heading(locale), None, html! {
            p class="muted" { (t::password_purpose_prefix(locale)) code { "/_login" } (t::password_purpose_suffix(locale)) }
            form method="post" action=(action_url) data-async data-async-target="#security-body" data-confirm=[has_password.then(|| t::change_password_confirm(locale))] {
                (PreEscaped(csrf))
                input type="hidden" name="security_action" value="set_password";
                // `username` in a hidden field, and `autocomplete` on every
                // control: without them a password manager cannot tell which
                // account this changes, nor which box is the new password —
                // it offers to fill the current one into all three.
                input type="hidden" name="username" value=(user.username) autocomplete="username";
                (field(Some("new-password"), &t::new_password_label(locale), Some(&t::clear_password_hint(locale)), html! {
                    input type="password" name="password" size="30" autocomplete="new-password" id="new-password";
                }))
                (field(Some("confirm-password"), &t::confirm_password_label(locale), None, html! {
                    input type="password" name="password_confirm" size="30" autocomplete="new-password" id="confirm-password";
                }))
                (confirm.field("password-reauth", locale))
                button type="submit" {
                    (if has_password { t::change_password_button(locale) } else { t::set_password_button(locale) })
                }
            }
        }))

        (settings_section(&t::two_factor_heading(locale), None, html! {
            @if user.totp_enabled {
                p class="muted" { (t::totp_active_hint(locale)) }
                form method="post" action=(action_url) data-async data-async-target="#security-body" data-confirm=(t::disable_totp_confirm(locale)) {
                    (PreEscaped(csrf))
                    input type="hidden" name="security_action" value="disable_totp";
                    (field(Some("totp-disable-code"), &t::reauth_label(locale), Some(&t::reauth_hint(locale)), html! {
                        input name="totp_code" size="24" placeholder=(t::totp_disable_placeholder(locale)) autocomplete="one-time-code" id="totp-disable-code";
                    }))
                    button type="submit" { (t::disable_totp_button(locale)) }
                }
            } @else if let Some(Pending { secret, ticket }) = pending {
                @let uri = totp::otpauth_uri("gitquarry", &user.username, secret);
                p class="muted" { (t::totp_scan_hint(locale)) }
                // The `otpauth:` URI carries the secret, so it is no `href`:
                // link checkers and extensions read those.
                (secret_block(&t::show_qr_button(locale), html! {
                    @if let Some(svg) = totp::qr_svg(&uri) {
                        div class="totp-qr" { (PreEscaped(svg)) }
                    }
                    span data-secret-uri hidden { (uri) }
                    button type="button" class="btn secondary secret-open" data-secret-open {
                        (t::totp_open_app_link(locale))
                    }
                }, locale))
                (secret_field(secret, locale))
                form method="post" action=(action_url) data-async data-async-target="#security-body" {
                    (PreEscaped(csrf))
                    input type="hidden" name="security_action" value="confirm_totp";
                    input type="hidden" name="enrolment" value=(ticket);
                    (field(Some("totp-confirm-code"), &t::totp_confirm_placeholder(locale), None, html! {
                        input name="totp_code" size="10" autocomplete="one-time-code" autofocus id="totp-confirm-code";
                    }))
                    button type="submit" { (t::confirm_totp_button(locale)) }
                }
            } @else {
                p class="muted" { (t::totp_inactive_hint(locale)) }
                form method="post" action=(action_url) data-async data-async-target="#security-body" {
                    (PreEscaped(csrf))
                    input type="hidden" name="security_action" value="enable_totp";
                    (confirm.field("totp-enable-reauth", locale))
                    button type="submit" { (t::enable_totp_button(locale)) }
                }
            }
        }))

        // Only once 2FA is actually on: recovery codes exist to get past a
        // lost authenticator, so there is nothing to show — or regenerate —
        // before there is an authenticator to lose.
        @if user.totp_enabled {
            (settings_section(&t::recovery_codes_heading(locale), None, html! {
                @if let Some(codes) = revealed_recovery_codes {
                    div class="alert alert-warn" { span class="alert-body" { (t::recovery_codes_reveal_warning(locale)) } }
                    (secret_field(&codes.join("\n"), locale))
                }
                p class="muted" { (t::recovery_codes_remaining_hint(locale, user.totp_recovery_codes.len())) }
                form method="post" action=(action_url) data-async data-async-target="#security-body" data-confirm=(t::regenerate_recovery_codes_confirm(locale)) {
                    (PreEscaped(csrf))
                    input type="hidden" name="security_action" value="regenerate_recovery_codes";
                    (field(Some("recovery-totp-code"), &t::reauth_label(locale), Some(&t::reauth_hint(locale)), html! {
                        input name="totp_code" size="24" placeholder=(t::regenerate_recovery_codes_placeholder(locale)) autocomplete="one-time-code" id="recovery-totp-code";
                    }))
                    button type="submit" { (t::regenerate_recovery_codes_button(locale)) }
                }
            }))
        }

        (passkeys)

        (settings_section(&t::sessions_heading(locale), None, html! {
            p class="muted" { (t::sessions_hint(locale)) }
            form method="post" action=(action_url) data-confirm=(t::revoke_sessions_confirm(locale)) {
                (PreEscaped(csrf))
                input type="hidden" name="security_action" value="revoke_sessions";
                button type="submit" { (t::revoke_sessions_button(locale)) }
            }
        }))
      }
    }
}
