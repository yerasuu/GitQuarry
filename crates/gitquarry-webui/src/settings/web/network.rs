//! `/_settings/network`.

use super::{Applies, field, is_async, render_page, require_admin, save, saved_in_bucket_prose};
use crate::auth::web::reauth::Confirmed;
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
pub(crate) struct NetworkForm {
    #[serde(default)]
    web_bind: String,
    #[serde(default)]
    ssh_bind: String,
    #[serde(default)]
    public_url: String,
    #[serde(default)]
    csrf: String,
}

fn render_network_page(
    settings: &ServerSettings,
    csrf: &str,
    message: Option<Flash>,
    locale: gitquarry_i18n::Locale,
) -> Html {
    use gitquarry_i18n::web::settings as t;
    html! {
        div id="network-body" {
            (saved_in_bucket_prose(Applies::AtStartup, locale))
            (PreEscaped(render_flash(message, locale)))
            (settings_section(&t::settings_network_heading(locale), None, html! {
                form method="post" action="/_settings/network" data-async data-async-target="#network-body" {
                    (PreEscaped(csrf))
                    div class="field" {
                        label for="settings-web-bind" { (t::settings_web_bind_label(locale)) }
                        input name="web_bind" value=(field(&settings.web_bind)) placeholder="127.0.0.1:8080" id="settings-web-bind";
                    }
                    div class="field" {
                        label for="settings-ssh-bind" { (t::settings_ssh_bind_label(locale)) }
                        input name="ssh_bind" value=(field(&settings.ssh_bind)) placeholder="127.0.0.1:2222" id="settings-ssh-bind";
                    }
                    div class="field" {
                        label for="settings-public-url" { (t::settings_public_url_label(locale)) }
                        input name="public_url" value=(field(&settings.public_url))
                            placeholder="https://git.example.com" size="50" id="settings-public-url";
                        span class="hint" { (t::settings_public_url_hint(locale)) }
                    }
                    p { button type="submit" { (t::settings_save_button(locale)) } }
                }
            }))
        }
    }
}

pub(crate) async fn handler_settings_network_get(State(ctx): State_, headers: HeaderMap) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, "/_settings/network").await {
        return Ok(resp);
    }
    let (settings, _etag) = storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    let locale = effective_locale(&ctx, &headers).await;
    let content = render_network_page(&settings, &csrf_field(&headers), None, locale);
    Ok(render_page(&ctx, &headers, "network", content, locale).await)
}

pub(crate) async fn handler_settings_network_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<NetworkForm>,
) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, "/_settings/network").await {
        return Ok(resp);
    }
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (current, etag) = storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    let change = server_settings::Network {
        web_bind: non_empty(form.web_bind),
        ssh_bind: non_empty(form.ssh_bind),
        public_url: non_empty(form.public_url),
    };
    let changed = change.apply(current.clone());
    let (settings, saved) = save(
        &ctx,
        &headers,
        "network",
        (&current, etag.as_deref()),
        changed,
        Confirmed::default(),
        locale,
    )
    .await?;
    let notice = gitquarry_i18n::web::settings::settings_saved_restart(locale);
    let flash = saved.as_ref().map_or_else(|e| Flash::Err(e), |()| Flash::Ok(&notice));
    let content = render_network_page(&settings, &csrf_field(&headers), Some(flash), locale);
    if is_async(&headers) {
        return Ok(axum::response::Html(content.into_string()).into_response());
    }
    Ok(render_page(&ctx, &headers, "network", content, locale).await)
}
