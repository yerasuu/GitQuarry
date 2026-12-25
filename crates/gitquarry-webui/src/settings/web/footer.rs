//! `/_settings/footer`.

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
use gitquarry_core::storage;
use gitquarry_core::storage::entities::ServerSettings;
use maud::{Markup, PreEscaped, html};

#[derive(serde::Deserialize)]
pub(crate) struct FooterForm {
    #[serde(default)]
    source_link: String,
    #[serde(default)]
    csrf: String,
}

fn render_footer_page(
    settings: &ServerSettings,
    csrf: &str,
    message: Option<Flash>,
    locale: gitquarry_i18n::Locale,
) -> Markup {
    use gitquarry_i18n::web::settings as t;
    html! {
        div id="footer-body" {
            (saved_in_bucket_prose(Applies::AtStartup, locale))
            (PreEscaped(render_flash(message, locale)))
            (settings_section(&t::settings_footer_heading(locale), Some(&t::settings_source_link_prose(locale)), html! {
                form method="post" action="/_settings/footer" data-async data-async-target="#footer-body" {
                    (PreEscaped(csrf))
                    div class="field" {
                        label { (t::settings_source_link_label(locale)) }
                        input name="source_link" value=(field(&settings.source_link))
                            placeholder="namespace/name" size="50";
                    }
                    p { button type="submit" { (t::settings_save_button(locale)) } }
                }
            }))
        }
    }
}

pub(crate) async fn handler_settings_footer_get(State(ctx): State_, headers: HeaderMap) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, "/_settings/footer").await {
        return Ok(resp);
    }
    let (settings, _etag) = storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    let locale = effective_locale(&ctx, &headers).await;
    let content = render_footer_page(&settings, &csrf_field(&headers), None, locale);
    Ok(render_page(&ctx, &headers, "footer", content, locale).await)
}

pub(crate) async fn handler_settings_footer_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<FooterForm>,
) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, "/_settings/footer").await {
        return Ok(resp);
    }
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (current, etag) = storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    let settings = ServerSettings {
        source_link: non_empty(form.source_link),
        ..current.clone()
    };
    let (settings, saved) = save(
        &ctx,
        &headers,
        "footer",
        &current,
        Ok(settings),
        etag.as_deref(),
        locale,
    )
    .await?;
    let notice = gitquarry_i18n::web::settings::settings_saved_restart(locale);
    let flash = saved.as_ref().map_or_else(|e| Flash::Err(e), |()| Flash::Ok(&notice));
    let content = render_footer_page(&settings, &csrf_field(&headers), Some(flash), locale);
    if is_async(&headers) {
        return Ok(axum::response::Html(content.into_string()).into_response());
    }
    Ok(render_page(&ctx, &headers, "footer", content, locale).await)
}
