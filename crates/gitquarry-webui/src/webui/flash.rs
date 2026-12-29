//! A one-line status message after a form submit (or the error page).
//!
//! Two ways in. A handler that renders its own page passes a [`Flash`] to
//! [`render_flash`] directly. A rejected mutation that redirects instead —
//! the shape a mutation should have, so the address bar ends up on a real
//! GET URL rather than on the POST target — goes through
//! [`super::error::AppError::flash_back`], which parks the reason in a
//! short-lived cookie ([`error_cookie`]) that [`super::flash_middleware`]
//! picks up, scopes into [`CURRENT_FLASH`] for
//! [`super::page_chrome::layout`] to render, and clears in that same
//! response so it shows exactly once.

/// Tagged so it renders as unambiguously ok/bad instead of every page
/// inventing its own "is this good or bad news" styling.
pub(crate) enum Flash<'a> {
    Ok(&'a str),
    Err(&'a str),
}

/// `alert` (alongside this project's own `flash`/`flash-ok`/`flash-err`) is
/// there only so `styler`'s `[data-alert-dismiss]` click handler — which
/// looks for a `.closest('.alert')` — finds this element; the class adds no
/// styling of its own here; `flash`/`flash-ok`/`flash-err` (this project's
/// own, loaded after `styler`'s in `page_chrome::STYLE`) still fully own
/// the background/text colors, unchanged from before.
pub(crate) fn render_flash(flash: Option<Flash>, locale: gitquarry_i18n::Locale) -> String {
    let dismiss = gitquarry_i18n::shared::dismiss_button(locale);
    match flash {
        None => String::new(),
        Some(Flash::Ok(m)) => maud::html! {
            p class="alert flash flash-ok" role="status" {
                span { (m) }
                span class="alert-dismiss" data-alert-dismiss role="button" tabindex="0" aria-label=(dismiss) { "×" }
            }
        }
        .into_string(),
        Some(Flash::Err(m)) => maud::html! {
            p class="alert flash flash-err" role="alert" {
                span { (m) }
                span class="alert-dismiss" data-alert-dismiss role="button" tabindex="0" aria-label=(dismiss) { "×" }
            }
        }
        .into_string(),
    }
}

/// Where a redirected flash lives between the POST and the GET that
/// displays it. Deliberately not a query parameter: a `?flash=` URL is a
/// link anyone can hand someone else, i.e. a way to put arbitrary text in
/// this instance's own alert styling.
pub(crate) const FLASH_COOKIE: &str = "gq_flash";

/// What was typed in a form whose submit is being sent back to its page, so
/// that the form shows it again. A cookie for the reason [`FLASH_COOKIE`] is
/// one.
pub(crate) const KEPT_COOKIE: &str = "gq_kept";

/// A field longer than this is cut, to stay within what a cookie holds.
const MAX_KEPT: usize = 256;

tokio::task_local! {
    /// This request's [`KEPT_COOKIE`] fields, scoped like [`CURRENT_FLASH`].
    pub(crate) static CURRENT_KEPT: Vec<(String, String)>;
}

/// The `Set-Cookie` value holding `fields` for the page a refusal goes back to.
pub(crate) fn kept_cookie(headers: &axum::http::HeaderMap, fields: &[(&str, &str)]) -> String {
    let mut encoded = form_urlencoded::Serializer::new(String::new());
    for (name, value) in fields {
        let cut: String = value.chars().take(MAX_KEPT).collect();
        encoded.append_pair(name, &cut);
    }
    let (_, cookie) = super::cookies::set_cookie(headers, KEPT_COOKIE, &encoded.finish(), 30);
    cookie
}

pub(crate) fn kept_from_cookie(headers: &axum::http::HeaderMap) -> Vec<(String, String)> {
    super::cookies::get_cookie(headers, KEPT_COOKIE)
        .map(|raw| form_urlencoded::parse(raw.as_bytes()).into_owned().collect())
        .unwrap_or_default()
}

/// What was typed as `name` in the submit this page answers, if it was refused.
pub(crate) fn kept(name: &str) -> Option<String> {
    CURRENT_KEPT
        .try_with(|fields| {
            fields
                .iter()
                .find(|(field, _)| field == name)
                .map(|(_, value)| value.clone())
        })
        .ok()
        .flatten()
}

/// A message longer than this is truncated rather than dropped. Cookies cap
/// around 4KB in every browser, and a raw error chain (git's stderr, an S3
/// key) can run longer than that; the operator-facing detail is in the log
/// either way.
const MAX_MESSAGE: usize = 512;

tokio::task_local! {
    /// This request's incoming flash, if the previous response set one.
    /// Scoped by [`super::flash_middleware`] so `layout` can render it
    /// without every handler having to thread it through — same reason
    /// [`super::locale_pref::CURRENT_LOCALE`] exists.
    pub(crate) static CURRENT_FLASH: Option<(bool, String)>;
}

/// The `Set-Cookie` value that parks `message` as an error flash — what
/// [`super::error::AppError::flash_back`] attaches to its own redirect,
/// rather than going through [`redirect`] (it has a status and a location
/// of its own to set).
pub(crate) fn error_cookie(headers: &axum::http::HeaderMap, message: &str) -> String {
    let (_, cookie) = super::cookies::set_cookie(headers, FLASH_COOKIE, &encode(false, message), 30);
    cookie
}

/// Whether `set_cookie`, a whole `Set-Cookie` value, is one [`error_cookie`] or
/// a failed [`redirect`] made.
pub(crate) fn is_error_cookie(set_cookie: &str) -> bool {
    set_cookie
        .strip_prefix(FLASH_COOKIE)
        .is_some_and(|rest| rest.starts_with("=e"))
}

/// A redirect to `to` that shows `message` there once, as an ok or an error
/// flash: for a mutation whose outcome is worth reporting even when it
/// didn't fail outright, such as a bulk action that worked on some items.
pub(crate) fn redirect(headers: &axum::http::HeaderMap, to: &str, ok: bool, message: &str) -> axum::response::Response {
    use axum::response::IntoResponse;
    let cookie = super::cookies::set_cookie(headers, FLASH_COOKIE, &encode(ok, message), 30);
    ([cookie], axum::response::Redirect::to(to)).into_response()
}

/// `o`/`e` tag plus the percent-encoded message — cookie values can't hold
/// `;`, `,` or whitespace raw.
fn encode(ok: bool, message: &str) -> String {
    let truncated: String = message.chars().take(MAX_MESSAGE).collect();
    let encoded: String = form_urlencoded::byte_serialize(truncated.as_bytes()).collect();
    format!("{}{encoded}", if ok { "o" } else { "e" })
}

/// Decodes what [`error_cookie`] or [`redirect`] set, `true` in the tuple
/// meaning "ok".
pub(crate) fn from_cookie(headers: &axum::http::HeaderMap) -> Option<(bool, String)> {
    let raw = super::cookies::get_cookie(headers, FLASH_COOKIE)?;
    let (tag, encoded) = raw.split_at_checked(1)?;
    let ok = match tag {
        "o" => true,
        "e" => false,
        _ => return None,
    };
    let decoded: String = form_urlencoded::parse(encoded.as_bytes())
        .map(|(k, v)| if v.is_empty() { k } else { v })
        .collect();
    (!decoded.is_empty()).then_some((ok, decoded))
}

/// Renders whatever [`super::flash_middleware`] scoped for this request —
/// what `layout` calls, so a redirected message lands on every page
/// without the handler that renders it knowing anything about flashes.
pub(crate) fn render_current(locale: gitquarry_i18n::Locale) -> String {
    CURRENT_FLASH
        .try_with(|flash| match flash {
            Some((true, m)) => render_flash(Some(Flash::Ok(m)), locale),
            Some((false, m)) => render_flash(Some(Flash::Err(m)), locale),
            None => String::new(),
        })
        .unwrap_or_default()
}
