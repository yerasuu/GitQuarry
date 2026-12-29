//! `/_settings/mirrors-cache`.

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
pub(crate) struct MirrorsCacheForm {
    #[serde(default)]
    mirrors_dir: String,
    #[serde(default)]
    mirrors_max_age: String,
    #[serde(default)]
    mirrors_max_size: String,
    #[serde(default)]
    mirrors_large_repo_threshold: String,
    #[serde(default)]
    csrf: String,
}

fn render_mirrors_cache_page(
    settings: &ServerSettings,
    csrf: &str,
    message: Option<Flash>,
    locale: gitquarry_i18n::Locale,
) -> Html {
    use gitquarry_i18n::web::settings as t;
    html! {
        div id="mirrors-cache-body" {
            (saved_in_bucket_prose(Applies::AtStartup, locale))
            (PreEscaped(render_flash(message, locale)))
            (settings_section(&t::settings_mirrors_cache_heading(locale), None, html! {
                form method="post" action="/_settings/mirrors-cache" data-async data-async-target="#mirrors-cache-body" {
                    (PreEscaped(csrf))
                    div class="field" {
                        label for="settings-mirrors-dir" { (t::settings_mirrors_dir_label(locale)) }
                        input name="mirrors_dir" value=(field(&settings.mirrors_dir))
                            placeholder=(t::settings_mirrors_dir_placeholder(locale)) size="50" id="settings-mirrors-dir";
                    }
                    div class="field" {
                        label for="settings-mirrors-max-age" { (t::settings_mirrors_max_age_label(locale)) }
                        input name="mirrors_max_age" value=(field(&settings.mirrors_max_age)) placeholder=(t::settings_mirrors_max_age_placeholder(locale)) id="settings-mirrors-max-age";
                    }
                    div class="field" {
                        label for="settings-mirrors-max-size" { (t::settings_mirrors_max_size_label(locale)) }
                        input name="mirrors_max_size" value=(field(&settings.mirrors_max_size)) placeholder=(t::settings_mirrors_max_size_placeholder(locale)) id="settings-mirrors-max-size";
                    }
                    div class="field" {
                        label for="settings-mirrors-large-repo-threshold" { (t::settings_mirrors_large_repo_threshold_label(locale)) }
                        input name="mirrors_large_repo_threshold" value=(field(&settings.mirrors_large_repo_threshold))
                            placeholder=(t::settings_mirrors_large_repo_threshold_placeholder(locale)) id="settings-mirrors-large-repo-threshold";
                    }
                    p { button type="submit" { (t::settings_save_button(locale)) } }
                }
            }))
        }
    }
}

pub(crate) async fn handler_settings_mirrors_cache_get(
    State(ctx): State_,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, "/_settings/mirrors-cache").await {
        return Ok(resp);
    }
    let (settings, _etag) = storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    let locale = effective_locale(&ctx, &headers).await;
    let content = render_mirrors_cache_page(&settings, &csrf_field(&headers), None, locale);
    Ok(render_page(&ctx, &headers, "mirrors-cache", content, locale).await)
}

pub(crate) async fn handler_settings_mirrors_cache_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<MirrorsCacheForm>,
) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, "/_settings/mirrors-cache").await {
        return Ok(resp);
    }
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (current, etag) = storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    let change = server_settings::MirrorsCache {
        dir: non_empty(form.mirrors_dir),
        max_age: non_empty(form.mirrors_max_age),
        max_size: non_empty(form.mirrors_max_size),
        large_repo_threshold: non_empty(form.mirrors_large_repo_threshold),
    };
    let changed = change.apply(current.clone());
    let (settings, saved) = save(
        &ctx,
        &headers,
        "mirrors_cache",
        (&current, etag.as_deref()),
        changed,
        Confirmed::default(),
        locale,
    )
    .await?;
    let notice = gitquarry_i18n::web::settings::settings_saved_restart(locale);
    let flash = saved.as_ref().map_or_else(|e| Flash::Err(e), |()| Flash::Ok(&notice));
    let content = render_mirrors_cache_page(&settings, &csrf_field(&headers), Some(flash), locale);
    if is_async(&headers) {
        return Ok(axum::response::Html(content.into_string()).into_response());
    }
    Ok(render_page(&ctx, &headers, "mirrors-cache", content, locale).await)
}
