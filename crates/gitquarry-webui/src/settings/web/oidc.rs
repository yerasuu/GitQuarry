//! `/_settings/oidc`. The admin who saves it confirms who they are: whoever
//! picks the provider picks who it says is signing in.

use super::{Applies, field, is_async, render_page, require_admin, save, saved_in_bucket_prose};
use crate::auth::web::reauth;
use crate::webui::PreEscaped;
use crate::webui::{
    AppError, Flash, State_, csrf_field, effective_locale, non_empty, render_flash, require_csrf, settings_section,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use gitquarry_core::domain::server_settings;
use gitquarry_core::storage;
use gitquarry_core::storage::entities::ServerSettings;
use maud::{Html, html};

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
    /// What [`reauth::confirm_access_change`] checks.
    #[serde(default)]
    reauth: String,
}

const OIDC_URL: &str = "/_settings/oidc";

fn render_oidc_page(
    settings: &ServerSettings,
    csrf: &str,
    confirm: &reauth::Control,
    message: Option<Flash>,
    locale: gitquarry_i18n::Locale,
) -> Html {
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
                form method="post" action=(OIDC_URL) data-async data-async-target="#oidc-body" data-confirm=(t::settings_oidc_save_confirm(locale)) {
                    (PreEscaped(csrf))
                    div class="field" {
                        label for="settings-oidc-issuer-url" { (t::settings_issuer_url_label(locale)) }
                        input name="oidc_issuer_url" value=(field(&settings.oidc_issuer_url)) placeholder="https://idp.example.com" size="50" id="settings-oidc-issuer-url";
                    }
                    div class="field" {
                        label for="settings-oidc-client-id" { (t::settings_client_id_label(locale)) }
                        input name="oidc_client_id" value=(field(&settings.oidc_client_id)) size="50" id="settings-oidc-client-id";
                    }
                    div class="field" {
                        label for="settings-oidc-client-secret" { (t::settings_client_secret_label(locale)) }
                        // No `value`: see `handler_settings_oidc_post` on why this one
                        // field is write-only. Blank means "unchanged".
                        input type="password" name="oidc_client_secret" size="50"
                            placeholder=(if settings.oidc_client_secret.is_some() { t::settings_client_secret_placeholder_unchanged(locale) } else { t::settings_client_secret_placeholder_unset(locale) }) id="settings-oidc-client-secret";
                    }
                    div class="field" {
                        label for="settings-oidc-redirect-base-url" { (t::settings_redirect_base_url_label(locale)) }
                        input name="oidc_redirect_base_url" value=(field(&settings.oidc_redirect_base_url))
                            placeholder=(t::settings_redirect_base_url_placeholder(locale)) size="50" id="settings-oidc-redirect-base-url";
                    }
                    (confirm.field("settings-oidc-reauth", locale))
                    p { button type="submit" { (t::settings_save_button(locale)) } }
                }
            }))
        }
    }
}

pub(crate) async fn handler_settings_oidc_get(State(ctx): State_, headers: HeaderMap) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, OIDC_URL).await {
        return Ok(resp);
    }
    let (settings, _etag) = storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    let locale = effective_locale(&ctx, &headers).await;
    let confirm = reauth::Control::for_access_change(&ctx, &headers, OIDC_URL).await;
    let content = render_oidc_page(&settings, &csrf_field(&headers), &confirm, None, locale);
    Ok(render_page(&ctx, &headers, "oidc", content, locale).await)
}

pub(crate) async fn handler_settings_oidc_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<OidcForm>,
) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, OIDC_URL).await {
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
    let confirmed = if changed.is_ok() {
        reauth::confirm_access_change(&ctx, &headers, &form.reauth, locale).await
    } else {
        Ok(reauth::Confirmed::default())
    };
    let (settings, saved) = match (confirmed, changed) {
        // The page can't give a typed secret back, so an async form is left as
        // it is: saved again without it, the secret would stay the former one.
        (Err(message), _) if is_async(&headers) => return Err(AppError::bad_request(anyhow::anyhow!(message))),
        (Err(message), typed) => (typed.unwrap_or_else(|refused| *refused.unsaved), Err(message)),
        (Ok(confirmed), changed) => {
            save(
                &ctx,
                &headers,
                "oidc",
                (&current, etag.as_deref()),
                changed,
                confirmed,
                locale,
            )
            .await?
        }
    };
    let notice = gitquarry_i18n::web::settings::settings_saved_restart(locale);
    let flash = saved.as_ref().map_or_else(|e| Flash::Err(e), |()| Flash::Ok(&notice));
    let confirm = reauth::Control::for_access_change(&ctx, &headers, OIDC_URL).await;
    let content = render_oidc_page(&settings, &csrf_field(&headers), &confirm, Some(flash), locale);
    if is_async(&headers) {
        return Ok(axum::response::Html(content.into_string()).into_response());
    }
    Ok(render_page(&ctx, &headers, "oidc", content, locale).await)
}
