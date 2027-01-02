//! Login for the web UI, two ways in, both resolving to the same
//! [`gitquarry_core::auth::entities::User`]:
//! - OIDC: the `/_login_oidc` -> IdP -> `/_callback` round trip, resolved
//!   against `access.json` by verified email.
//! - password: a plain username/password form, POSTed to `/_login`,
//!   resolved against `access.json` by username + [`User::password_hash`].
//!   Any user can have a password, not just admins — `User::is_admin` is
//!   what actually grants the admin pages, same as it would via OIDC.
//!
//! `/_login` (GET) is the shared landing page: it shows the password form
//! only if some user actually has one set (else there'd be nothing to log
//! into), plus an OIDC link if that's configured too, so callers that
//! redirect there (the admin-page gate, the private-repo gate) don't need to
//! know which method is in use. Either resolves to the same [`User`] on
//! every request that cares (admin pages, `private` repos) via
//! [`current_user`].
//!
//! No server-side session store: every cookie this module sets is sealed
//! with the process's own [`gitquarry_core::crypto::Cipher`] (same one that encrypts
//! everything uploaded to the bucket, different AAD namespace — see
//! [`gitquarry_core::app::AppContext::cipher`]). Nothing about a session survives
//! only in memory; a restart doesn't log anyone out, and there's nothing to
//! garbage-collect.

use crate::webui::{
    AppError, State_, effective_locale, esc, get_cookie, is_local_redirect, layout_for_viewer, set_cookie, url_encode,
};
use anyhow::{Context, Result};
use axum::extract::{Form, Query, State};
use axum::http::{Extensions, HeaderMap};
use axum::response::{Html, IntoResponse, Redirect, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use gitquarry_core::app::{AppContext, Attempt};
use gitquarry_core::auth::entities::User;
use gitquarry_core::storage::uid::Uid;
use gitquarry_wire::time::unix_secs;
use maud::html;
use openidconnect::core::{CoreAuthPrompt, CoreAuthenticationFlow};
use openidconnect::{AuthorizationCode, CsrfToken, Nonce, PkceCodeChallenge, PkceCodeVerifier, Scope, TokenResponse};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const FLOW_COOKIE: &str = "oidc-flow";
const FLOW_TTL_SECS: i64 = 600;
pub(crate) const SESSION_COOKIE: &str = "web-session";
const SESSION_TTL: Duration = Duration::from_secs(7 * 86400);
pub(super) const PENDING_TOTP_COOKIE: &str = "pending-totp";
/// Anchors the CSRF token on `/_login`'s own form. Everything else in this
/// app double-submits against the session cookie, which by definition
/// doesn't exist yet here — see [`crate::webui::require_csrf_for`].
pub(crate) const LOGIN_CSRF_COOKIE: &str = "login-csrf";
/// Same order as [`FLOW_TTL_SECS`]: long enough to fill in a form, short
/// enough that a stale one isn't worth keeping.
const LOGIN_CSRF_TTL_SECS: i64 = 600;
/// Shorter than [`FLOW_TTL_SECS`]: this step is one code entry, not an IdP
/// round trip.
const PENDING_TOTP_TTL_SECS: i64 = 300;
/// How long a sign-in through the provider also confirms who is there, for an
/// account with nothing else to confirm it with (`super::reauth`).
const RECENT_SIGN_IN_SECS: u64 = 300;

/// What survives the redirect to the IdP and back: the CSRF/nonce/PKCE
/// values `openidconnect` generated for this attempt, plus where to send
/// the browser once login succeeds.
///
/// `exp` is the real deadline. The `Max-Age` on the cookie only tells a
/// *cooperating* browser when to drop it — a client that keeps sending the
/// sealed blob past that point would otherwise get an indefinitely
/// replayable flow, since nothing server-side was checking. Same reason
/// [`SessionCookie`] carries its own `exp` rather than trusting `Max-Age`.
#[derive(Serialize, Deserialize)]
struct FlowCookie {
    csrf: String,
    nonce: String,
    pkce_verifier: String,
    return_to: String,
    #[serde(default)]
    exp: u64,
    /// The account a signed-in browser is confirming it is still its owner:
    /// the round trip must come back as this one, or it changes nothing.
    /// `None` for a plain login.
    #[serde(default)]
    confirm: Option<Uid>,
}

/// How a session's owner proved who they were.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Method {
    Password,
    Totp,
    Passkey,
    Oidc,
    /// One that another release seals: reading it must not end the session.
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Authentication {
    how: Method,
    /// Unix seconds. `None` when the provider sent the browser back without
    /// saying when it last asked for a credential: it may have been days ago.
    at: Option<u64>,
}

/// Who a session cookie names, before it's resolved against `access.json`
/// (re-read on every request — see [`current_user`], not cached here).
#[derive(Serialize, Deserialize)]
enum SessionSubject {
    Email(String),
    Username(String),
}

#[derive(Serialize, Deserialize)]
struct SessionCookie {
    subject: SessionSubject,
    exp: u64,
    /// The subject's `User::session_epoch` when this cookie was issued —
    /// see that field for why.
    #[serde(default)]
    epoch: u64,
    /// The subject's `User::uid` when this cookie was issued. A username or
    /// an email is free again once its account is deleted, and a new
    /// account starts back at epoch `0`; its uid is new, so a cookie of the
    /// old account never opens the new one. `None` (a cookie sealed before
    /// this field existed, or an OIDC login no account matched yet) opens
    /// nothing.
    #[serde(default)]
    uid: Option<Uid>,
    /// `None` in a cookie sealed before this field existed, which counts as
    /// not recently authenticated. A release without the field ignores it.
    #[serde(default)]
    auth: Option<Authentication>,
}

/// What survives the redirect from `/_login` to `/_login_totp` and back: the
/// account whose password already matched (this cookie is only
/// proof of *that*, never trusted as proof the code will also match — see
/// [`handler_login_totp_post`], which re-fetches the user fresh) plus where
/// to send the browser once the code verifies too.
#[derive(Serialize, Deserialize)]
pub(super) struct PendingTotpCookie {
    pub(super) username: String,
    /// As [`SessionCookie::uid`]: another account may have the name by now.
    /// `None` in a cookie sealed before this field existed, which is worth
    /// nothing.
    #[serde(default)]
    uid: Option<Uid>,
    /// As [`SessionCookie::epoch`]: a new password, or signing out everywhere,
    /// also ends the logins that the old one had half-way.
    #[serde(default)]
    epoch: u64,
    pub(super) return_to: String,
    /// The real deadline on the "password already matched" claim — see
    /// [`FlowCookie::exp`] for why `Max-Age` alone isn't one.
    #[serde(default)]
    exp: u64,
}

impl PendingTotpCookie {
    fn new(user: &User, return_to: String) -> Self {
        Self {
            username: user.username.clone(),
            uid: Some(user.uid.clone()),
            epoch: user.session_epoch,
            return_to,
            exp: deadline(PENDING_TOTP_TTL_SECS),
        }
    }

    /// Whether `user`, as stored now, is still who proved the first factor.
    pub(super) fn holds_for(&self, user: &User) -> bool {
        self.uid.as_ref() == Some(&user.uid) && self.epoch == user.session_epoch
    }
}

/// Rejects anything that isn't an in-app path, so a crafted `?return_to=`
/// can't turn our own `/_login` into an open redirect to an attacker's site.
/// See [`is_local_redirect`] for what counts as safe.
pub(super) fn safe_return_to(s: &str) -> &str {
    if is_local_redirect(s) { s } else { "/" }
}

/// Unix seconds `ttl_secs` from now — how every short-lived cookie here
/// stamps its own deadline. `0` on a clock that can't produce one, which
/// [`expired`] then treats as already past.
pub(super) fn deadline(ttl_secs: i64) -> u64 {
    SystemTime::now()
        .checked_add(Duration::from_secs(ttl_secs.max(0) as u64))
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `true` if `exp` is in the past. Used on the way *in*, so a cookie a
/// client chose to keep past its `Max-Age` is rejected on its own terms.
pub(super) fn expired(exp: u64) -> bool {
    exp < unix_secs()
}

fn is_recent(at: u64) -> bool {
    unix_secs().saturating_sub(at) <= RECENT_SIGN_IN_SECS
}

fn build_session_cookie(
    headers: &HeaderMap,
    cipher: &gitquarry_core::crypto::Cipher,
    subject: SessionSubject,
    account: Option<&User>,
    auth: Authentication,
) -> Result<(axum::http::HeaderName, String)> {
    let session = SessionCookie {
        subject,
        exp: deadline(SESSION_TTL.as_secs() as i64),
        epoch: account.map_or(0, |u| u.session_epoch),
        uid: account.map(|u| u.uid.clone()),
        auth: Some(auth),
    };
    let sealed = cipher.seal(
        SESSION_COOKIE,
        &serde_json::to_vec(&session)?,
        gitquarry_core::crypto::CompressionStrategy::None,
    )?;
    Ok(set_cookie(
        headers,
        SESSION_COOKIE,
        &B64.encode(sealed),
        SESSION_TTL.as_secs() as i64,
    ))
}

/// Finishes a login that proved everything the account asks for: plants
/// the session cookie on `response` (a redirect, or `passkey.js`'s JSON)
/// and clears the `spent` flow cookies that got it there. The one place a
/// username-subject session is issued, so the password, TOTP and passkey
/// doors can't drift apart on its flags or its epoch.
pub(super) fn issue_session(
    headers: &HeaderMap,
    cipher: &gitquarry_core::crypto::Cipher,
    user: &User,
    how: Method,
    spent: &[&str],
    mut response: Response,
    locale: gitquarry_i18n::Locale,
) -> Result<Response, AppError> {
    let session = build_session_cookie(
        headers,
        cipher,
        SessionSubject::Username(user.username.clone()),
        Some(user),
        Authentication {
            how,
            at: Some(unix_secs()),
        },
    )?;
    let cleared = spent.iter().map(|name| set_cookie(headers, name, "", 0));
    for (header, value) in std::iter::once(session).chain(cleared) {
        response.headers_mut().append(
            header,
            value
                .parse()
                .context(gitquarry_i18n::shared::auth::building_set_cookie(locale))?,
        );
    }
    Ok(response)
}

/// A fresh anchor value for [`LOGIN_CSRF_COOKIE`], plus the `Set-Cookie`
/// that plants it. The value is a sealed blob rather than raw randomness
/// only because the cipher is already at hand and seals with a random
/// nonce, so every call produces a distinct, unguessable string — nothing
/// here ever reads the plaintext back, the value is opaque by design.
fn new_login_csrf(
    headers: &HeaderMap,
    cipher: &gitquarry_core::crypto::Cipher,
) -> Result<(String, (axum::http::HeaderName, String))> {
    let sealed = cipher.seal(
        LOGIN_CSRF_COOKIE,
        &deadline(LOGIN_CSRF_TTL_SECS).to_le_bytes(),
        gitquarry_core::crypto::CompressionStrategy::None,
    )?;
    let value = B64.encode(sealed);
    let cookie = set_cookie(headers, LOGIN_CSRF_COOKIE, &value, LOGIN_CSRF_TTL_SECS);
    Ok((value, cookie))
}

/// `true` if at least one user has a password set — what [`handler_login`]
/// checks to decide whether the password form is worth showing at all, and
/// what the admin-page gate checks to know whether *some* login method
/// exists (alongside `ctx.oidc`). Fails closed (`false`) on a fetch error,
/// same as the private-repo visibility check.
///
/// See `access::any_password_login` for what it costs.
pub(crate) async fn password_login_available(ctx: &AppContext) -> bool {
    gitquarry_core::auth::access::any_password_login(ctx.backend().as_ref(), &ctx.cipher)
        .await
        .unwrap_or(false)
}

/// `true` if the admin/repo-settings gates should actually enforce — what
/// `crate::settings::web::require_admin` and
/// `crate::webui::repo_settings::require_repo_authority` read before
/// deciding whether to check anything at all.
///
/// Deliberately NOT [`password_login_available`], even though the happy
/// paths agree: that one answers "is the password form worth rendering",
/// where collapsing a fetch error into `false` is harmless. Here `false`
/// means *skip the gate*, so the same collapse would turn a transient
/// backend blip into anonymous access to `/_settings`, `/_users`,
/// `/_audit` and every repo's settings page for as long as it lasted. An
/// unreadable counter or user record is "can't tell", and can't-tell has to
/// keep the gate closed — only an instance where no user record holds a
/// password is left to the bootstrap grant.
pub(crate) async fn login_enforced(ctx: &AppContext) -> bool {
    if ctx.oidc.is_some() {
        return true;
    }
    gitquarry_core::auth::access::any_password_login(ctx.backend().as_ref(), &ctx.cipher)
        .await
        .unwrap_or(true)
}

/// `GET /_login`: the shared landing page. Straight to the IdP with no
/// intermediate page when OIDC is the only method configured (unchanged
/// behavior from before password login existed); otherwise a page with
/// whichever of the password form / OIDC link actually apply.
pub(crate) async fn handler_login(
    State(ctx): State_,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let locale = effective_locale(&ctx, &headers).await;
    let return_to = params
        .get("return_to")
        .map(|s| safe_return_to(s).to_string())
        .unwrap_or_else(|| "/".to_string());

    let password_login = password_login_available(&ctx).await;
    let passkey_login = super::passkey::sign_in_relying_party(&ctx).await.is_some();
    if !password_login && !passkey_login {
        return handler_login_oidc(State(ctx), Query(params), headers).await;
    }

    // A fresh anchor per visit rather than reusing whatever the request
    // already carried: this page is where the token is handed out, so
    // rotating it here keeps a stale one from staying valid indefinitely.
    let (anchor, (cookie_header, cookie_value)) = new_login_csrf(&headers, &ctx.cipher)?;
    let csrf = crate::webui::csrf_token(&anchor);
    let body = html! {
        div class="auth-card" {
        h1 { (gitquarry_i18n::web::auth::login::login_title(locale)) }
        @if password_login {
            (login_form(locale, &return_to, "", None, &csrf))
        }
        @if passkey_login {
            (super::passkey::sign_in_control(
                &gitquarry_i18n::web::auth::login::passkey_sign_in_button(locale),
                "/_login/passkey",
                &csrf,
                &return_to,
            ))
        }
        @if ctx.oidc.is_some() {
            p { a href=(format!("/_login_oidc?return_to={}", url_encode(&return_to))) { (gitquarry_i18n::web::auth::login::log_in_with_oidc_link(locale)) } }
        }
        }
    }
    .into_string();
    let mut resp = Html(layout_for_viewer(&ctx, &headers, "login", "", &body, "", locale).await).into_response();
    resp.headers_mut().insert(
        cookie_header,
        cookie_value
            .parse()
            .context(gitquarry_i18n::shared::auth::building_set_cookie(locale))?,
    );
    Ok(resp)
}

/// The password-login form — shared by the GET landing page (`error: None`)
/// and the POST handler on a rejected attempt, so a wrong username/password
/// or a lockout re-shows this same form (username preserved, password left
/// blank) instead of losing it to a separate error page. Both credential
/// fields get marked invalid together on error, never just one — same
/// "don't tell a guesser which half was wrong" reasoning `handler_login_local`
/// already documents for its constant-time hash check.
fn login_form(
    locale: gitquarry_i18n::Locale,
    return_to: &str,
    username: &str,
    error: Option<&str>,
    csrf: &str,
) -> maud::Html {
    let field_class = if error.is_some() { "field invalid" } else { "field" };
    html! {
        form method="post" action="/_login" {
            input type="hidden" name="csrf" value=(csrf);
            input type="hidden" name="return_to" value=(return_to);
            div class=(field_class) {
                label for="login-username" { (gitquarry_i18n::web::auth::login::username_label(locale)) }
                input type="text" name="username" size="30" value=(username) id="login-username" autocomplete="username" autofocus;
            }
            div class=(field_class) {
                label for="login-password" { (gitquarry_i18n::web::auth::login::password_label(locale)) }
                input type="password" name="password" id="login-password" size="30" autocomplete="current-password";
                @if let Some(msg) = error {
                    div class="field-error" { (msg) }
                }
            }
            p { button type="submit" { (gitquarry_i18n::web::auth::login::log_in_button(locale)) } }
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct LocalLoginForm {
    username: String,
    password: String,
    #[serde(default)]
    return_to: String,
    #[serde(default)]
    csrf: String,
}

/// `POST /_login`: the password form submit. Always runs an Argon2
/// verification even when the username doesn't match any user, against a
/// fixed dummy hash — so a wrong username doesn't return faster than a wrong
/// password would and give a guesser a signal either way. Rate-limited per
/// submitted username and per client (see [`gitquarry_core::app::LoginAttempts`]):
/// decided before Argon2 even runs, so a refused attempt costs nothing
/// extra per request either.
pub(crate) async fn handler_login_local(
    State(ctx): State_,
    headers: HeaderMap,
    extensions: Extensions,
    Form(form): Form<LocalLoginForm>,
) -> Result<Response, AppError> {
    let locale = effective_locale(&ctx, &headers).await;
    // Before anything else, including the lockout check: a cross-site form
    // must not be able to drive this endpoint at all. Logging someone into
    // an account the attacker controls is the whole attack — everything the
    // victim then does happens inside it.
    crate::webui::require_csrf_for(&headers, LOGIN_CSRF_COOKIE, &form.csrf)?;
    // A rejected attempt re-renders this same form, so it needs a token the
    // retry will still pass: the anchor cookie is unchanged and still on the
    // request, so derive from that rather than rotating mid-flow.
    let csrf = get_cookie(&headers, LOGIN_CSRF_COOKIE)
        .map(|value| crate::webui::csrf_token(&value))
        .unwrap_or_default();
    let client = gitquarry_core::api::limits::client(&ctx, &headers, &extensions);
    let refused = match ctx.login_attempts.begin(Some(&client), &form.username) {
        Attempt::After(wait) => {
            tokio::time::sleep(wait).await;
            false
        }
        Attempt::Refused => true,
    };

    let user = if refused {
        None
    } else {
        gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, &form.username)
            .await?
            .0
    };
    let password_ok = !refused
        && gitquarry_core::auth::password::verify_or_dummy(
            &form.password,
            user.as_ref().and_then(|u| u.password_hash.as_deref()),
        )
        .await;
    let Some(user) = user.filter(|_| password_ok) else {
        let (status, message) = if refused {
            (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                gitquarry_i18n::shared::auth::too_many_failed_attempts(locale),
            )
        } else {
            (
                axum::http::StatusCode::BAD_REQUEST,
                gitquarry_i18n::shared::auth::wrong_username_or_password(locale),
            )
        };
        let body = login_form(locale, &form.return_to, &form.username, Some(&message), &csrf).into_string();
        return Ok((
            status,
            Html(layout_for_viewer(&ctx, &headers, "login", "", &body, "", locale).await),
        )
            .into_response());
    };
    ctx.login_attempts.succeeded(Some(&client), &form.username);

    let return_to = safe_return_to(&form.return_to).to_string();

    if user.totp_enabled {
        // Password alone isn't enough for this account — hold off on the
        // real session cookie until `/_login_totp` also verifies a code.
        let pending = PendingTotpCookie::new(&user, return_to);
        let sealed = ctx.cipher.seal(
            PENDING_TOTP_COOKIE,
            &serde_json::to_vec(&pending)?,
            gitquarry_core::crypto::CompressionStrategy::None,
        )?;
        let (header, value) = set_cookie(
            &headers,
            PENDING_TOTP_COOKIE,
            &B64.encode(sealed),
            PENDING_TOTP_TTL_SECS,
        );
        let mut resp = Redirect::to("/_login_totp").into_response();
        resp.headers_mut().insert(
            header,
            value
                .parse()
                .context(gitquarry_i18n::shared::auth::building_set_cookie(locale))?,
        );
        return Ok(resp);
    }

    issue_session(
        &headers,
        &ctx.cipher,
        &user,
        Method::Password,
        &[],
        Redirect::to(&return_to).into_response(),
        locale,
    )
}

/// `GET /_login_totp`: the "enter your code" interstitial, only meaningful
/// right after a password just verified for a 2FA-enabled user. Without a
/// live pending cookie (expired, or navigated here directly) this just sends
/// the browser back to the start rather than showing a dead-end form.
pub(crate) async fn handler_login_totp_get(State(ctx): State_, headers: HeaderMap) -> Result<Response, AppError> {
    let Some(pending) = get_cookie(&headers, PENDING_TOTP_COOKIE) else {
        return Ok(Redirect::to("/_login").into_response());
    };
    // Anchored on the pending cookie rather than the session, same shape
    // `/_login` uses with `LOGIN_CSRF_COOKIE`: this step finishes the very
    // login flow that token exists to protect, and no session exists yet.
    let csrf = crate::webui::csrf_token(&pending);
    let locale = effective_locale(&ctx, &headers).await;
    let body = html! {
        form method="post" action="/_login_totp" {
            input type="hidden" name="csrf" value=(csrf);
            div class="field" {
                label for="login-code" { (gitquarry_i18n::web::auth::login::code_label(locale)) }
                input name="code" size="10" autofocus id="login-code";
            }
            p { button type="submit" { (gitquarry_i18n::web::auth::login::verify_button(locale)) } }
        }
        @if super::passkey::second_factor_offered(&ctx, &headers, locale).await {
            (super::passkey::sign_in_control(
                &gitquarry_i18n::web::auth::login::use_passkey_instead_button(locale),
                "/_login_totp/passkey",
                &csrf,
                "",
            ))
        }
    }
    .into_string();
    Ok(Html(layout_for_viewer(&ctx, &headers, "two-factor verification", "", &body, "", locale).await).into_response())
}

#[derive(Deserialize)]
pub(crate) struct TotpLoginForm {
    code: String,
    #[serde(default)]
    csrf: String,
}

/// The pending-TOTP claim this request carries: the password matched
/// for `username` less than [`PENDING_TOTP_TTL_SECS`] ago. Shared by the
/// code step and the passkey second factor, which finish the same login, and
/// good for nothing until [`pending_account`] finds the account it holds for.
pub(super) fn open_pending_totp(
    ctx: &AppContext,
    headers: &HeaderMap,
    locale: gitquarry_i18n::Locale,
) -> Result<PendingTotpCookie, AppError> {
    let raw = get_cookie(headers, PENDING_TOTP_COOKIE)
        .context(gitquarry_i18n::shared::auth::no_totp_login_in_progress(locale))
        .map_err(AppError::bad_request)?;
    let sealed = B64
        .decode(raw)
        .context(gitquarry_i18n::shared::auth::invalid_totp_cookie(locale))
        .map_err(AppError::bad_request)?;
    let plain = ctx
        .cipher
        .open(PENDING_TOTP_COOKIE, &sealed)
        .map_err(AppError::bad_request)?;
    let pending: PendingTotpCookie =
        serde_json::from_slice(&plain).context(gitquarry_i18n::shared::auth::corrupt_totp_cookie(locale))?;
    if expired(pending.exp) {
        return Err(no_login_in_progress(locale));
    }
    Ok(pending)
}

pub(super) fn no_login_in_progress(locale: gitquarry_i18n::Locale) -> AppError {
    AppError::bad_request(anyhow::anyhow!(
        "{}",
        gitquarry_i18n::shared::auth::no_totp_login_in_progress(locale)
    ))
}

/// The account `pending` is for, as it is stored now.
///
/// # Errors
///
/// It is gone, or its password or sessions have changed since: the login has to
/// start again.
pub(super) async fn pending_account(
    ctx: &AppContext,
    pending: &PendingTotpCookie,
    locale: gitquarry_i18n::Locale,
) -> Result<User, AppError> {
    gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, &pending.username)
        .await?
        .0
        .filter(|user| pending.holds_for(user))
        .ok_or_else(|| no_login_in_progress(locale))
}

/// `POST /_login_totp`: verifies `code` against the pending cookie's
/// username's stored secret. Rate-limited via the *same* [`gitquarry_core::app::LoginAttempts`]
/// keyed by that username — a code-guessing attempt after a correct password
/// counts against the exact same lockout bucket a password-guessing attempt
/// would, no second lockout mechanism needed. Re-fetches the user fresh
/// rather than trusting anything from the cookie beyond whose it is (same
/// "the store is what's actually trusted" doctrine as [`current_user`]): if
/// 2FA got disabled mid-flow, `totp_enabled` is checked against the current
/// record and this correctly fails instead of trusting a stale claim.
pub(crate) async fn handler_login_totp_post(
    State(ctx): State_,
    headers: HeaderMap,
    extensions: Extensions,
    Form(form): Form<TotpLoginForm>,
) -> Result<Response, AppError> {
    let locale = effective_locale(&ctx, &headers).await;
    // Same reasoning as `/_login`'s own check, one step later in the same
    // flow: a cross-site form that completes someone else's second factor
    // lands them inside an account they didn't choose.
    crate::webui::require_csrf_for(&headers, PENDING_TOTP_COOKIE, &form.csrf)?;
    let pending = open_pending_totp(&ctx, &headers, locale)?;

    let client = gitquarry_core::api::limits::client(&ctx, &headers, &extensions);
    match ctx.login_attempts.begin(Some(&client), &pending.username) {
        Attempt::After(wait) => tokio::time::sleep(wait).await,
        Attempt::Refused => {
            return Err(AppError::too_many_requests(anyhow::anyhow!(
                "{}",
                gitquarry_i18n::shared::auth::too_many_failed_attempts(locale)
            )));
        }
    }

    let user = pending_account(&ctx, &pending, locale).await?;
    // The step the code matched, kept rather than discarded: a code is
    // valid across three 30s steps, so without spending the step here an
    // observed code stays usable for up to 90s after its owner logged in.
    let matched_step = user
        .totp_secret
        .as_deref()
        .filter(|_| user.totp_enabled)
        .and_then(|secret| gitquarry_auth_crypto::totp::matching_step(secret, form.code.trim()))
        .filter(|step| *step > user.totp_last_step);
    // Written before the session is built: if the CAS loses to another
    // login racing this one, that other login spent the step and this one
    // is a replay.
    let code_ok = match matched_step {
        Some(step) => gitquarry_core::auth::domain::user::record_totp_step(&ctx, &pending.username, step).await?,
        None => false,
    };
    // A live TOTP code always wins outright; only bother spending a
    // recovery code (one-time use — see `domain::user::consume_recovery_code`)
    // when the submitted string didn't already verify as one.
    let recovery_ok = !code_ok
        && gitquarry_core::auth::domain::user::consume_recovery_code(&ctx, &pending.username, form.code.trim()).await?;
    if !code_ok && !recovery_ok {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::auth::incorrect_code(locale)
        )));
    }
    ctx.login_attempts.succeeded(Some(&client), &pending.username);

    issue_session(
        &headers,
        &ctx.cipher,
        &user,
        Method::Totp,
        &[PENDING_TOTP_COOKIE],
        Redirect::to(&pending.return_to).into_response(),
        locale,
    )
}

/// `GET /_login_oidc`: starts the IdP round trip (was the whole body of
/// `/_login` before local admin login existed).
///
/// With `?confirm=1` a signed-in account confirms it is still its owner: the
/// provider is asked for a credential even if it remembers the browser.
pub(crate) async fn handler_login_oidc(
    State(ctx): State_,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let locale = effective_locale(&ctx, &headers).await;
    let client = ctx
        .oidc
        .as_ref()
        .context(gitquarry_i18n::shared::oidc::oidc_not_configured(locale))
        .map_err(AppError::bad_request)?;

    let confirm = if params.contains_key("confirm") {
        current_user(&ctx, &headers).await.map(|me| me.uid)
    } else {
        None
    };

    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();
    let mut request = client
        .authorize_url(
            CoreAuthenticationFlow::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        )
        .add_scope(Scope::new("email".to_string()))
        .set_pkce_challenge(pkce_challenge);
    if confirm.is_some() {
        request = request.add_prompt(CoreAuthPrompt::Login).set_max_age(Duration::ZERO);
    }
    let (auth_url, csrf, nonce) = request.url();

    let return_to = params
        .get("return_to")
        .map(|s| safe_return_to(s).to_string())
        .unwrap_or_else(|| "/".to_string());
    let flow = FlowCookie {
        csrf: csrf.secret().clone(),
        nonce: nonce.secret().clone(),
        pkce_verifier: pkce_verifier.secret().clone(),
        return_to,
        exp: deadline(FLOW_TTL_SECS),
        confirm,
    };
    let sealed = ctx.cipher.seal(
        FLOW_COOKIE,
        &serde_json::to_vec(&flow)?,
        gitquarry_core::crypto::CompressionStrategy::None,
    )?;
    let (header, value) = set_cookie(&headers, FLOW_COOKIE, &B64.encode(sealed), FLOW_TTL_SECS);

    let mut resp = Redirect::to(auth_url.as_str()).into_response();
    resp.headers_mut().insert(
        header,
        value
            .parse()
            .context(gitquarry_i18n::shared::auth::building_set_cookie(locale))?,
    );
    Ok(resp)
}

#[derive(Deserialize)]
pub(crate) struct CallbackParams {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// The live OIDC round trip this browser started.
fn open_flow(ctx: &AppContext, headers: &HeaderMap, locale: gitquarry_i18n::Locale) -> Result<FlowCookie, AppError> {
    let raw = get_cookie(headers, FLOW_COOKIE)
        .context(gitquarry_i18n::shared::oidc::no_oidc_login_in_progress(locale))
        .map_err(AppError::bad_request)?;
    let sealed = B64
        .decode(raw)
        .context(gitquarry_i18n::shared::oidc::invalid_oidc_flow_cookie(locale))
        .map_err(AppError::bad_request)?;
    let plain = ctx.cipher.open(FLOW_COOKIE, &sealed).map_err(AppError::bad_request)?;
    let flow: FlowCookie =
        serde_json::from_slice(&plain).context(gitquarry_i18n::shared::oidc::corrupt_oidc_flow_cookie(locale))?;
    if expired(flow.exp) {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::oidc::no_oidc_login_in_progress(locale)
        )));
    }
    Ok(flow)
}

pub(crate) async fn handler_callback(
    State(ctx): State_,
    Query(params): Query<CallbackParams>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let locale = effective_locale(&ctx, &headers).await;
    let client = ctx
        .oidc
        .as_ref()
        .context(gitquarry_i18n::shared::oidc::oidc_not_configured(locale))
        .map_err(AppError::bad_request)?;

    if let Some(err) = params.error {
        let desc = params.error_description.unwrap_or_default();
        let refusal = anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::oidc::oidc_provider_rejected_login(locale, &err, &desc)
        );
        // Whoever was confirming still has a session and a form to go back to.
        let confirming = open_flow(&ctx, &headers, locale)
            .ok()
            .filter(|flow| flow.confirm.is_some() && params.state.as_ref() == Some(&flow.csrf));
        return Err(match confirming {
            Some(flow) => AppError::flash_back(&headers, &flow.return_to, refusal),
            None => AppError::bad_request(refusal),
        });
    }
    let code = params
        .code
        .context(gitquarry_i18n::shared::oidc::missing_code_param(locale))
        .map_err(AppError::bad_request)?;
    let state = params
        .state
        .context(gitquarry_i18n::shared::oidc::missing_state_param(locale))
        .map_err(AppError::bad_request)?;

    let flow = open_flow(&ctx, &headers, locale)?;
    if flow.csrf != state {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::oidc::oidc_state_mismatch(locale)
        )));
    }

    let http_client = openidconnect::reqwest::ClientBuilder::new()
        .redirect(openidconnect::reqwest::redirect::Policy::none())
        .build()
        .context(gitquarry_i18n::shared::oidc::failed_to_build_oidc_client(locale))?;

    let token_response = client
        .exchange_code(AuthorizationCode::new(code))
        .set_pkce_verifier(PkceCodeVerifier::new(flow.pkce_verifier))
        .request_async(&http_client)
        .await
        .context(gitquarry_i18n::shared::oidc::code_token_exchange_failed(locale))?;

    let id_token = token_response
        .id_token()
        .context(gitquarry_i18n::shared::oidc::oidc_missing_id_token(locale))?;
    let nonce = Nonce::new(flow.nonce);
    let claims = id_token
        .claims(&client.id_token_verifier(), &nonce)
        .context(gitquarry_i18n::shared::oidc::failed_to_verify_id_token(locale))?;

    // Nothing short of an explicit `true` will do. Identity here is the
    // email and nothing else (`SessionSubject::Email`), so an IdP that
    // merely *omits* the claim — or one where anyone may self-register an
    // address — would otherwise let an attacker sign up as an existing
    // account's email and be handed that account.
    if claims.email_verified() != Some(true) {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::oidc::oidc_email_not_verified(locale)
        )));
    }
    let email = claims
        .email()
        .context(gitquarry_i18n::shared::oidc::id_token_missing_email_claim(locale))?
        .as_str()
        .to_string();

    // The epoch and uid have to be stamped in at issue time, so the account
    // behind this verified email gets resolved here rather than only later
    // in `current_user`. No match is not an error: the cookie is simply
    // useless, and stays so even once an account takes this email.
    let account = gitquarry_core::auth::access::resolve_by_email(ctx.backend().as_ref(), &ctx.cipher, &email)
        .await
        .ok()
        .flatten();

    let asked_at = claims
        .auth_time()
        .map(|at| u64::try_from(at.timestamp()).unwrap_or(0).min(unix_secs()));
    let asked_at = if let Some(expected) = &flow.confirm {
        let refuse = |message: String| AppError::flash_back(&headers, &flow.return_to, anyhow::anyhow!(message));
        // Both ends: somebody else may have signed in here, or at the
        // provider, since the round trip started.
        let me = current_user(&ctx, &headers).await;
        if [&account, &me]
            .iter()
            .any(|user| user.as_ref().map(|u| &u.uid) != Some(expected))
        {
            return Err(refuse(gitquarry_i18n::shared::oidc::confirmed_as_another_account(
                locale,
            )));
        }
        // It was told to ask again, so without the claim the answer itself is
        // the time.
        let at = asked_at.unwrap_or_else(unix_secs);
        if !is_recent(at) {
            return Err(refuse(gitquarry_i18n::shared::oidc::provider_did_not_ask_again(locale)));
        }
        Some(at)
    } else {
        asked_at
    };

    // An account that enrolled TOTP keeps its second factor whichever door
    // the first one came through — the IdP proved the email, not that this
    // is the person who holds the authenticator.
    if let Some(user) = account.as_ref().filter(|u| u.totp_enabled) {
        let pending = PendingTotpCookie::new(user, flow.return_to.clone());
        let sealed = ctx.cipher.seal(
            PENDING_TOTP_COOKIE,
            &serde_json::to_vec(&pending)?,
            gitquarry_core::crypto::CompressionStrategy::None,
        )?;
        let (pending_header, pending_value) = set_cookie(
            &headers,
            PENDING_TOTP_COOKIE,
            &B64.encode(sealed),
            PENDING_TOTP_TTL_SECS,
        );
        let (clear_header, clear_value) = set_cookie(&headers, FLOW_COOKIE, "", 0);
        let mut resp = Redirect::to("/_login_totp").into_response();
        let resp_headers = resp.headers_mut();
        resp_headers.append(
            pending_header,
            pending_value
                .parse()
                .context(gitquarry_i18n::shared::auth::building_set_cookie(locale))?,
        );
        resp_headers.append(
            clear_header,
            clear_value
                .parse()
                .context(gitquarry_i18n::shared::auth::building_set_cookie(locale))?,
        );
        return Ok(resp);
    }

    let (session_header, session_value) = build_session_cookie(
        &headers,
        &ctx.cipher,
        SessionSubject::Email(email),
        account.as_ref(),
        Authentication {
            how: Method::Oidc,
            at: asked_at,
        },
    )?;
    let (clear_header, clear_value) = set_cookie(&headers, FLOW_COOKIE, "", 0);

    let mut resp = Redirect::to(&flow.return_to).into_response();
    let resp_headers = resp.headers_mut();
    resp_headers.append(
        session_header,
        session_value
            .parse()
            .context(gitquarry_i18n::shared::auth::building_set_cookie(locale))?,
    );
    resp_headers.append(
        clear_header,
        clear_value
            .parse()
            .context(gitquarry_i18n::shared::auth::building_set_cookie(locale))?,
    );
    Ok(resp)
}

#[derive(Deserialize)]
pub(crate) struct LogoutForm {
    #[serde(default)]
    csrf: String,
}

/// `POST /_logout`, not `GET`: logging out is a state change, and as a
/// plain link any third-party page could trigger it (an `<img src>` was
/// enough). Harmless next to a real CSRF target, but it's a free denial of
/// service against someone else's session, and the form + token this now
/// needs is the same machinery every other mutation here already uses.
pub(crate) async fn handler_logout(headers: HeaderMap, Form(form): Form<LogoutForm>) -> Result<Response, AppError> {
    crate::webui::require_csrf(&headers, &form.csrf)?;
    let (header, value) = set_cookie(&headers, SESSION_COOKIE, "", 0);
    let mut resp = Redirect::to("/").into_response();
    resp.headers_mut()
        .insert(header, value.parse().expect("logout cookie always valid"));
    Ok(resp)
}

tokio::task_local! {
    /// Memoizes [`current_user`]'s result for the rest of the request it
    /// was first computed in — scoped alongside
    /// [`gitquarry_core::app::REQUEST_BACKEND`] by
    /// `webui::request_cache_middleware`. A single page render calls
    /// `current_user` many times over (a permission check, `topnav`,
    /// theme/locale/text-size/density prefs, ...); `RequestCache` already
    /// serves the repeat *raw* read from memory, but every one of those
    /// calls still paid to decrypt the cookie and deserialize the `User`
    /// again. This doesn't weaken the "never cached across requests"
    /// invariant [`current_user`]'s own doc comment describes — the memo
    /// never outlives the one request that computed it, same as
    /// `RequestCache` itself.
    pub(crate) static CURRENT_USER_MEMO: std::cell::RefCell<Option<Option<User>>>;
}

/// The [`User`] the current request's session cookie resolves to, or `None`
/// for anything short of a fully valid, unexpired session naming a user
/// that still exists — never an error. The cookie only proves "this email
/// was IdP-verified recently" or "this username's password matched at
/// login time"; the per-entity store (re-read every call, never cached
/// *across requests*) is still what actually grants access, so removing a
/// user (or clearing their `password_hash`) revokes them immediately even
/// with a live cookie — [`CURRENT_USER_MEMO`] only dedupes repeat calls
/// within the one request that's already using whatever answer this
/// function first gave it.
pub(crate) async fn current_user(ctx: &AppContext, headers: &HeaderMap) -> Option<User> {
    if let Ok(Some(memoized)) = CURRENT_USER_MEMO.try_with(|cell| cell.borrow().clone()) {
        return memoized;
    }
    let user = current_user_uncached(ctx, headers).await;
    // `try_with` rather than `with`: outside a request (a background sweep,
    // with no scope set up) there's simply
    // nothing to memoize into, which is fine — it only ever saves a repeat
    // call within a request that scoped it.
    let _ = CURRENT_USER_MEMO.try_with(|cell| *cell.borrow_mut() = Some(user.clone()));
    user
}

/// What the request's session cookie says, unexpired but not yet checked
/// against the account it names: [`current_user`] does that.
fn open_session(ctx: &AppContext, headers: &HeaderMap) -> Option<SessionCookie> {
    let raw = get_cookie(headers, SESSION_COOKIE)?;
    let sealed = B64.decode(raw).ok()?;
    let plain = ctx.cipher.open(SESSION_COOKIE, &sealed).ok()?;
    let session: SessionCookie = serde_json::from_slice(&plain).ok()?;
    (!expired(session.exp)).then_some(session)
}

/// Whether the provider asked the session's owner for a credential within the
/// last [`RECENT_SIGN_IN_SECS`]. Only for a request [`current_user`] already
/// resolved to an account.
pub(super) fn recently_signed_in_by_oidc(ctx: &AppContext, headers: &HeaderMap) -> bool {
    open_session(ctx, headers)
        .and_then(|session| session.auth)
        .is_some_and(|auth| auth.how == Method::Oidc && auth.at.is_some_and(is_recent))
}

async fn current_user_uncached(ctx: &AppContext, headers: &HeaderMap) -> Option<User> {
    let session = open_session(ctx, headers)?;
    let user = match session.subject {
        SessionSubject::Email(email) => {
            gitquarry_core::auth::access::resolve_by_email(ctx.backend().as_ref(), &ctx.cipher, &email)
                .await
                .ok()?
        }
        SessionSubject::Username(username) => {
            gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, &username)
                .await
                .ok()?
                .0
        }
    }?;
    // The stored record is what's actually trusted, `session_epoch` and
    // `uid` included: a cookie issued before the account's last credential
    // change names a user who still exists but whose sessions were revoked,
    // and one issued to a deleted account names whoever took its name or
    // email since — cases a stateless cookie can't express on its own.
    (session.epoch == user.session_epoch && session.uid.as_ref() == Some(&user.uid)).then_some(user)
}

/// Pre-rendered snippet for [`crate::webui::layout`]'s topnav. `/_login` always
/// works — local username/password login exists independent of OIDC — so
/// the link is shown whenever there's no active session, not gated on
/// `ctx.oidc`.
pub(crate) async fn topnav(ctx: &AppContext, headers: &HeaderMap) -> String {
    let locale = effective_locale(ctx, headers).await;
    match current_user(ctx, headers).await {
        Some(user) => {
            let u = url_encode(&user.username);
            // `<details><summary>` — click-to-toggle/keyboard support from
            // the browser itself, no JS (see the stylesheet's `#topbar
            // details.dropdown` rules). The 4 links inside it used to sit
            // flat in the nav; grouping them under one "account" trigger is
            // the one dropdown this pass adds. `/_repos` stays flat, right
            // next to the trigger — it's the logged-in viewer's own repo
            // dashboard, not an account-settings link, so it belongs beside
            // `/_groups`/`/_new` in the main nav rather than tucked away
            // behind a click.
            let admin_link = if user.is_admin {
                format!(
                    "<a href=\"/_settings/footer\">{}</a>",
                    gitquarry_i18n::web::chrome::admin_nav(locale)
                )
            } else {
                String::new()
            };
            #[cfg(feature = "tracker")]
            let notifications = crate::webui::repo::issues::nav_link(ctx, &user, locale)
                .await
                .into_string();
            #[cfg(not(feature = "tracker"))]
            let notifications = "";
            format!(
                "<a href=\"/_repos\">{}</a>{notifications}{admin_link}<details class=\"dropdown\"><summary>{}{}</summary><div class=\"dropdown-menu\">\
                 <a href=\"/_profile/{u}\">{}</a>\
                 <a href=\"/_account/favorites\">{}</a>\
                 <a href=\"/_account/security\">{}</a>\
                 <a href=\"/_account/profile\">{}</a>\
                 <form method=\"post\" action=\"/_logout\" class=\"dropdown-form\">{}<button type=\"submit\">{}</button></form>\
                 </div></details>",
                gitquarry_i18n::web::chrome::my_repos_nav(locale),
                crate::webui::identicon::account_avatar(&user.username, user.avatar_content_type.as_deref())
                    .into_string(),
                esc(&user.username),
                gitquarry_i18n::web::chrome::profile_tab(locale),
                gitquarry_i18n::web::chrome::favorites_tab(locale),
                gitquarry_i18n::web::chrome::security_tab(locale),
                gitquarry_i18n::web::chrome::account_settings_tab(locale),
                crate::webui::csrf_field(headers),
                gitquarry_i18n::web::auth::login::logout_link(locale)
            )
        }
        None => format!(
            "<a href=\"/_login\">{}</a>",
            gitquarry_i18n::web::auth::login::login_link(locale)
        ),
    }
}
