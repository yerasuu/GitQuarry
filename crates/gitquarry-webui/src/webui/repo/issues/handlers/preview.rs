use super::resolve_readable;
use crate::auth::web::login;
use crate::webui::{AppError, State_, effective_locale, require_csrf, tracker_client};
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use gitquarry_core::domain::repo_lookup::NamedRepo;
use gitquarry_i18n::web::repo::issues as t;

/// Upper bound on what `POST /_markdown/preview` renders. Far above any
/// real issue body; it exists so the preview can't be used to make the
/// server parse arbitrarily large input.
const MAX_PREVIEW_BYTES: usize = 64 * 1024;

#[derive(serde::Deserialize)]
pub(crate) struct PreviewForm {
    repo: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    csrf: String,
}

/// `POST /_markdown/preview` — the body rendered exactly as it would be once
/// saved (same renderer, same raw-HTML and URL-scheme stripping), as an HTML
/// fragment for `composer.js` to drop into its preview pane.
///
/// Needs a session, a CSRF token and view access to `repo`, so it is not an
/// open markdown oracle, and `#N`/`!N` links resolve only against that repo,
/// which the caller can already read. Anonymous callers get a bare 401, not
/// the login redirect the form handlers answer with, because a `fetch` would
/// follow it and show the login page as the preview.
pub(crate) async fn handler_preview_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<PreviewForm>,
) -> Result<Response, AppError> {
    if login::current_user(&ctx, &headers).await.is_none() {
        return Ok(StatusCode::UNAUTHORIZED.into_response());
    }
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    if form.body.len() > MAX_PREVIEW_BYTES {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "{}",
            t::composer_preview_too_large(locale, MAX_PREVIEW_BYTES)
        )));
    }
    let (NamedRepo { resolved, .. }, name) = resolve_readable(&ctx, &headers, &form.repo, locale).await?;
    let viewer = tracker_client::viewer(&ctx, &headers, &resolved).await?;
    let html = super::super::render_body(&ctx, &resolved, &viewer, &name, &form.body).await;
    Ok((
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        html,
    )
        .into_response())
}
