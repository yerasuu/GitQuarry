//! `/_settings/oidc`.

use super::Applies;
use super::field;
use super::is_async;
use super::render_page;
use super::require_admin;
use super::save;
use super::saved_in_bucket_prose;
use crate::webui::{
    AppError, Flash, State_, csrf_field, effective_locale, non_empty, render_flash, require_csrf, settings_section,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use gitquarry_core::domain::server_settings;
use gitquarry_core::storage;
use gitquarry_core::storage::entities::ServerSettings;
use maud::{Markup, PreEscaped, html};

#[derive(serde::Deserialize)]
pub(crate) struct OidcForm {
    #[serde(default)]
    oidc_issuer_url: String,
    #[serde(default)]
    oidc_client_id: String,
    #[serde(default)]
    oidc_client_secret: String,
    #[serde(default)]
    oidc_redirect_base_url: String,
    #[serde(default)]
    csrf: String,
}

fn render_oidc_page(
    settings: &ServerSettings,
    csrf: &str,
    message: Option<Flash>,
    locale: gitquarry_i18n::Locale,
) -> Markup {
    use gitquarry_i18n::web::settings as t;
    html! {
        div id="oidc-body" {
            (saved_in_bucket_prose(Applies::AtStartup, locale))
            (PreEscaped(render_flash(message, locale)))
            (settings_section(&t::settings_oidc_heading(locale), None, html! {
                p class="muted" {
                    (t::settings_oidc_intro_gates(locale)) code { "/_settings" } ", " code { "/_users" } ", "
                    (t::settings_oidc_intro_tab(locale))
                    a href="/_users" { "/_users" } (t::settings_oidc_intro_see(locale)) code { "private" } (t::settings_oidc_intro_private(locale))
                    a href="/_users" { "/_users" } (t::settings_oidc_intro_see_there(locale))
                }
                form method="post" action="/_settings/oidc" data-async data-async-target="#oidc-body" data-confirm=(t::settings_oidc_save_confirm(locale)) {
                    (PreEscaped(csrf))
                    div class="field" {
                        label { (t::settings_issuer_url_label(locale)) }
                        input name="oidc_issuer_url" value=(field(&settings.oidc_issuer_url)) placeholder="https://idp.example.com" size="50";
                    }
                    div class="field" {
                        label { (t::settings_client_id_label(locale)) }
                        input name="oidc_client_id" value=(field(&settings.oidc_client_id)) size="50";
                    }
                    div class="field" {
                        label { (t::settings_client_secret_label(locale)) }
                        // No `value`: see `handler_settings_oidc_post` on why this one
                        // field is write-only. Blank means "unchanged".
                        input type="password" name="oidc_client_secret" size="50"
                            placeholder=(if settings.oidc_client_secret.is_some() { t::settings_client_secret_placeholder_unchanged(locale) } else { t::settings_client_secret_placeholder_unset(locale) });
                    }
                    div class="field" {
                        label { (t::settings_redirect_base_url_label(locale)) }
                        input name="oidc_redirect_base_url" value=(field(&settings.oidc_redirect_base_url))
                            placeholder=(t::settings_redirect_base_url_placeholder(locale)) size="50";
                    }
                    p { button type="submit" { (t::settings_save_button(locale)) } }
                }
            }))
        }
    }
}

pub(crate) async fn handler_settings_oidc_get(State(ctx): State_, headers: HeaderMap) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, "/_settings/oidc").await {
        return Ok(resp);
    }
    let (settings, _etag) = storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    let locale = effective_locale(&ctx, &headers).await;
    let content = render_oidc_page(&settings, &csrf_field(&headers), None, locale);
    Ok(render_page(&ctx, &headers, "oidc", content, locale).await)
}

pub(crate) async fn handler_settings_oidc_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<OidcForm>,
) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, "/_settings/oidc").await {
        return Ok(resp);
    }
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (current, etag) = storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    let change = server_settings::Oidc {
        issuer_url: non_empty(form.oidc_issuer_url),
        client_id: non_empty(form.oidc_client_id),
        // `render_oidc_page` never echoes the stored secret back, since
        // `type="password"` hides it from the screen but not from the page
        // source, where it would sit in plain text for anything that reads the
        // DOM or caches the response. So blank has to mean "as it is".
        client_secret: non_empty(form.oidc_client_secret),
        redirect_base_url: non_empty(form.oidc_redirect_base_url),
    };
    let changed = change.apply(current.clone());
    let (settings, saved) = save(&ctx, &headers, "oidc", &current, changed, etag.as_deref(), locale).await?;
    let notice = gitquarry_i18n::web::settings::settings_saved_restart(locale);
    let flash = saved.as_ref().map_or_else(|e| Flash::Err(e), |()| Flash::Ok(&notice));
    let content = render_oidc_page(&settings, &csrf_field(&headers), Some(flash), locale);
    if is_async(&headers) {
        return Ok(axum::response::Html(content.into_string()).into_response());
    }
    Ok(render_page(&ctx, &headers, "oidc", content, locale).await)
}
