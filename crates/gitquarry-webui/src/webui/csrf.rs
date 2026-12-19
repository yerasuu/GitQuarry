//! CSRF protection via double-submit-cookie: a token *derived* from the
//! session cookie, echoed back as a hidden form field.

use super::cookies::get_cookie;
use super::error::AppError;
use axum::http::HeaderMap;
use sha2::{Digest, Sha256};

/// Hidden `<input>` carrying this request's CSRF token — double-submit-
/// cookie, derived from the session cookie rather than needing a second
/// one. An attacker's cross-site form can make the browser attach the
/// cookie automatically (`SameSite=Lax` already blocks most of that — see
/// [`super::cookies::set_cookie`] — this is defense in depth for what it
/// doesn't: older browsers, some subdomain-cookie edge cases), but can't
/// read the cookie's value (`HttpOnly`) to derive this field's value.
///
/// [`csrf_token`], not the cookie's own value: the token goes into the
/// markup of every authenticated page, so making it *be* the session
/// would put a live credential in the DOM, in view-source, and in
/// anything that caches or copies the response — and would hand full
/// account access to any injection that can read one element, which is
/// exactly what `HttpOnly` exists to prevent. A one-way digest is enough
/// here: an attacker who can't read the cookie can't compute the token,
/// and one who *can* read it doesn't need the token.
///
/// Empty string with no session: only logged-in-required actions carry it
/// (see [`require_csrf`]) — there's nothing meaningful to protect on an
/// anonymous POST like the text-size toggle.
pub(crate) fn csrf_field(headers: &HeaderMap) -> String {
    match anchor_cookie(headers) {
        Some(anchor) => {
            let token = csrf_token(&anchor);
            maud::html! { input type="hidden" name="csrf" value=(token); }.into_string()
        }
        None => String::new(),
    }
}

tokio::task_local! {
    /// This request's [`csrf_field`], scoped by
    /// `webui::request_cache_middleware` so `layout`'s topbar toggles can
    /// carry it without every caller of `layout` threading headers through.
    pub(crate) static CURRENT_CSRF_FIELD: String;
}

/// [`CURRENT_CSRF_FIELD`], or nothing outside a request that scoped it.
pub(crate) fn current_csrf_field() -> String {
    CURRENT_CSRF_FIELD.try_with(Clone::clone).unwrap_or_default()
}

/// The cookie [`csrf_field`] and [`require_csrf`] derive their token from:
/// the session, else the bootstrap grant. During the bootstrap window the
/// admin gates accept the grant in place of a session, so without this
/// fallback every admin form there (creating the first admin included)
/// would render no token and fail verification. The grant is `HttpOnly` and
/// sealed just like the session, so it anchors the double-submit equally
/// well; whether it is *live* is for the gates to decide, not this one.
fn anchor_cookie(headers: &HeaderMap) -> Option<String> {
    get_cookie(headers, crate::auth::web::login::SESSION_COOKIE)
        .or_else(|| get_cookie(headers, super::bootstrap::BOOTSTRAP_COOKIE))
}

/// The CSRF token for a given session-cookie value: a plain SHA256 of it,
/// hex. Deterministic (so it needs no server-side storage and survives a
/// restart, same as the sealed cookie itself) and one-way (so publishing it
/// in every form doesn't publish the session). No keying: this isn't
/// authenticating a message, it's proving the submitter could read a cookie
/// they can't read cross-origin.
pub(crate) fn csrf_token(cookie_value: &str) -> String {
    let digest = Sha256::digest(cookie_value.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// [`require_csrf`] against an arbitrary cookie rather than the session.
///
/// `/_login` needs exactly this protection before any session exists — a
/// cross-site form that logs someone into an account the attacker controls
/// still leaves that person working inside it — but has no session cookie to
/// derive a token from, so it carries its own short-lived one
/// (`crate::auth::web::login::LOGIN_CSRF_COOKIE`). Same double-submit shape
/// either way, just told which cookie is the anchor.
pub(crate) fn require_csrf_for(headers: &HeaderMap, cookie_name: &str, submitted: &str) -> Result<(), AppError> {
    let expected = get_cookie(headers, cookie_name)
        .map(|value| csrf_token(&value))
        .unwrap_or_default();
    if expected.is_empty() || !ct_eq(submitted, &expected) {
        let locale = super::locale_pref::cookie_locale(headers).unwrap_or(gitquarry_i18n::Locale::DEFAULT);
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::invalid_csrf(locale)
        )));
    }
    Ok(())
}

/// Constant-time comparison — the token is a full-length digest (not a
/// low-entropy secret an online guesser could feasibly narrow down), but a
/// byte-at-a-time short-circuit costs nothing to avoid either.
fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Rejects a POST whose submitted `csrf` field doesn't match this request's
/// own session cookie (see [`csrf_field`]) — call after
/// [`super::guards::require_login`] (there's no session to compare against
/// otherwise) on every handler that mutates something on behalf of a
/// logged-in user.
pub(crate) fn require_csrf(headers: &HeaderMap, submitted: &str) -> Result<(), AppError> {
    let expected = anchor_cookie(headers)
        .map(|anchor| csrf_token(&anchor))
        .unwrap_or_default();
    if expected.is_empty() || !ct_eq(submitted, &expected) {
        // Sync-only fallback (no `ctx`, so no `effective_locale`'s
        // account-default lookup here): the explicit cookie override, else
        // the built-in default — same as every other locale resolution's
        // first tier, just missing the account-preference middle tier.
        let locale = super::locale_pref::cookie_locale(headers).unwrap_or(gitquarry_i18n::Locale::DEFAULT);
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::invalid_csrf(locale)
        )));
    }
    Ok(())
}
