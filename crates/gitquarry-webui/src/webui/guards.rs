//! Shared auth guard: "is anyone logged in", and what makes it ask again.

use super::escaping::url_encode;
use crate::auth::web::login::CURRENT_USER_MEMO;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use gitquarry_core::app::{AppContext, REQUEST_BACKEND};
use std::cell::RefCell;

/// `Ok(user)` for any logged-in session, admin or not — shared by every
/// `/_account/*` self-service section ([`crate::auth::web::security`],
/// [`crate::auth::web::favorites`], [`crate::auth::web::appearance`], ...)
/// that needs an identity to scope its action to, unlike
/// `crate::settings::web::require_admin` there's no "login not configured ->
/// stay open" exemption: self-service inherently needs a session.
/// `return_to_page` is the page to bounce back to after `/_login` (e.g.
/// `/_account/security`) — each caller's own path, not a client-submitted
/// one. No separate "is this the caller's own profile" guard exists
/// anymore: none of these URLs carry a `{username}` segment to check
/// against in the first place — see `crate::webui::account_settings_page`'s
/// own doc comment for why.
pub(crate) async fn require_login(
    ctx: &gitquarry_core::app::AppContext,
    headers: &HeaderMap,
    return_to_page: &str,
) -> Result<gitquarry_core::auth::entities::User, Box<Response>> {
    match crate::auth::web::login::current_user(ctx, headers).await {
        Some(user) => Ok(user),
        None => Err(Box::new(
            Redirect::to(&format!("/_login?return_to={}", url_encode(return_to_page))).into_response(),
        )),
    }
}

/// Runs `work` with nothing remembered of what the request has read so far, the
/// session's account included. For what comes after a body: its sender decides
/// how long it takes, and what let the request in may have been taken away
/// meanwhile. `work` has to check all of it itself, [`require_login`] first.
pub(crate) async fn by_what_is_stored_now<T>(ctx: &AppContext, work: impl Future<Output = T>) -> T {
    let work = REQUEST_BACKEND.scope(ctx.latest_backend(), work);
    CURRENT_USER_MEMO.scope(RefCell::new(None), work).await
}

/// The `GET` fallback of a POST-only `/_<target>/{*repo}` route: back to the
/// repo the path names, with `query` (`""` or `?view=...`) appended.
///
/// The wildcard arrives percent-decoded, so `%2Fevil.com` is `/evil.com` by
/// now and `format!("/{repo}")` would be the protocol-relative `//evil.com`.
/// [`gitquarry_core::validate::sanitize_path`] drops empty segments and
/// rejects the rest of what can't be a repo name; a rejected path lands on
/// the index.
pub(crate) fn repo_mutation_redirect(repo: &str, query: &str) -> Response {
    if let Ok(repo) = gitquarry_core::validate::sanitize_path(repo) {
        Redirect::to(&format!("/{}{query}", url_encode(&repo))).into_response()
    } else {
        Redirect::to("/").into_response()
    }
}
