//! `/_settings/external-mirrors`.

use super::{Applies, is_async, render_page, require_admin, save, saved_in_bucket_prose};
use crate::auth::web::reauth::Confirmed;
use crate::webui::PreEscaped;
use crate::webui::{
    AppError, Flash, State_, csrf_field, effective_locale, render_flash, require_csrf, settings_section,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use gitquarry_core::domain::server_settings;
use gitquarry_core::storage;
use gitquarry_core::storage::entities::ServerSettings;
use maud::{Html, html};

#[derive(serde::Deserialize)]
pub(crate) struct ExternalMirrorsForm {
    /// One host per line or comma-separated.
    /// Extra hosts only: the forges with a built-in client are always
    /// allowed and aren't in this field.
    #[serde(default)]
    mirror_extra_hosts: String,
    #[serde(default)]
    csrf: String,
}

fn render_external_mirrors_page(
    settings: &ServerSettings,
    csrf: &str,
    message: Option<Flash>,
    locale: gitquarry_i18n::Locale,
) -> Html {
    use gitquarry_i18n::web::settings as t;
    html! {
        div id="external-mirrors-body" {
            (saved_in_bucket_prose(Applies::Live, locale))
            (PreEscaped(render_flash(message, locale)))
            (settings_section(&t::settings_external_mirrors_heading(locale), Some(&t::settings_mirror_hosts_prose(locale)), html! {
                p class="muted" {
                    (t::settings_mirror_hosts_builtin_prefix(locale))
                    code { (gitquarry_mirror_external::validate::BUILTIN_HOSTS.join(", ")) }
                    (t::settings_mirror_hosts_builtin_suffix(locale))
                }
                form method="post" action="/_settings/external-mirrors" data-async data-async-target="#external-mirrors-body" {
                    (PreEscaped(csrf))
                    div class="field" {
                        label for="settings-mirror-extra-hosts" { (t::settings_mirror_hosts_label(locale)) }
                        textarea name="mirror_extra_hosts" rows="4" cols="50"
                            placeholder="gitlab.tudominio.com\n*.gitea.interno" id="settings-mirror-extra-hosts" { (settings.mirror_extra_hosts.join("\n")) }
                    }
                    p { button type="submit" { (t::settings_save_button(locale)) } }
                }
            }))
        }
    }
}

pub(crate) async fn handler_settings_external_mirrors_get(
    State(ctx): State_,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, "/_settings/external-mirrors").await {
        return Ok(resp);
    }
    let (settings, _etag) = storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    let locale = effective_locale(&ctx, &headers).await;
    let content = render_external_mirrors_page(&settings, &csrf_field(&headers), None, locale);
    Ok(render_page(&ctx, &headers, "external-mirrors", content, locale).await)
}

pub(crate) async fn handler_settings_external_mirrors_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<ExternalMirrorsForm>,
) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, "/_settings/external-mirrors").await {
        return Ok(resp);
    }
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (current, etag) = storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    let change = server_settings::ExternalMirrorHosts::parse(&form.mirror_extra_hosts);
    let changed = change.apply(current.clone());
    let (settings, saved) = save(
        &ctx,
        &headers,
        "external_mirrors",
        (&current, etag.as_deref()),
        changed,
        Confirmed::default(),
        locale,
    )
    .await?;
    let stored = gitquarry_i18n::shared::saved_to_bucket(locale);
    let flash = saved.as_ref().map_or_else(|e| Flash::Err(e), |()| Flash::Ok(&stored));
    let content = render_external_mirrors_page(&settings, &csrf_field(&headers), Some(flash), locale);
    if is_async(&headers) {
        return Ok(axum::response::Html(content.into_string()).into_response());
    }
    Ok(render_page(&ctx, &headers, "external-mirrors", content, locale).await)
}
