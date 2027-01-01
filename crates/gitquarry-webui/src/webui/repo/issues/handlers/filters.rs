//! `/_issues/filters` and `/_issues/filters/delete`: the list's saved filters,
//! kept on the caller's own account.

use super::resolve_readable;
use crate::webui::{AppError, State_, effective_locale, flash, require_csrf, require_login, url_encode};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use gitquarry_core::auth::domain::user::{self, FilterRefused};
use gitquarry_core::domain::repo_lookup::NamedRepo;
use gitquarry_i18n::web::repo::issues as t;

#[derive(Default)]
struct FilterForm {
    repo: String,
    name: String,
    q: String,
    csrf: String,
}

impl FilterForm {
    fn parse(body: &[u8]) -> Self {
        let mut form = Self::default();
        for (key, value) in form_urlencoded::parse(body) {
            match key.as_ref() {
                "repo" => form.repo = value.into_owned(),
                "name" => form.name = value.into_owned(),
                "q" => form.q = value.into_owned(),
                "csrf" => form.csrf = value.into_owned(),
                _ => {}
            }
        }
        form
    }
}

/// Refusals the user caused go back to the list as a flash; any other failure
/// is a fault and surfaces as one.
fn outcome(headers: &HeaderMap, back: &str, result: anyhow::Result<()>, done: String) -> Result<Response, AppError> {
    match result {
        Ok(()) => Ok(flash::redirect(headers, back, true, &done)),
        Err(e) => match e.downcast_ref::<FilterRefused>() {
            Some(refused) => Ok(flash::redirect(headers, back, false, &refused.0)),
            None => Err(AppError::from(e)),
        },
    }
}

/// Saves `q` as `name` for this repo. Needs only view access, like any other
/// signed-in action on the list, since the filter is the caller's own.
pub(crate) async fn handler_filter_save_post(
    State(ctx): State_,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let form = FilterForm::parse(&body);
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (NamedRepo { resolved, .. }, name) = resolve_readable(&ctx, &headers, &form.repo, locale).await?;
    let back = format!("/{}?view=issues&q={}", url_encode(&name), url_encode(&form.q));
    let result = user::save_filter(&ctx, &me.username, &resolved.uid, &form.name, &form.q, locale).await;
    outcome(&headers, &back, result, t::filter_saved(locale))
}

/// Deletes the caller's filter `name` for this repo.
pub(crate) async fn handler_filter_delete_post(
    State(ctx): State_,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, AppError> {
    let form = FilterForm::parse(&body);
    let me = match require_login(&ctx, &headers, &format!("/{}", url_encode(&form.repo))).await {
        Ok(u) => u,
        Err(resp) => return Ok(*resp),
    };
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (NamedRepo { resolved, .. }, name) = resolve_readable(&ctx, &headers, &form.repo, locale).await?;
    let back = format!("/{}?view=issues", url_encode(&name));
    let result = user::delete_filter(&ctx, &me.username, &resolved.uid, &form.name, locale).await;
    outcome(&headers, &back, result, t::filter_deleted(locale))
}
