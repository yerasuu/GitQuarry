//! `.conf/global.json`-backed server settings (network binds, mirrors cache,
//! external-mirror allowlist, OIDC, backup) — one real page per concern under
//! `/_settings/<section>` (`footer`/`network`/`mirrors-cache`/
//! `external-mirrors`/`oidc`/`backup`), same shape [`crate::webui::account_settings_page`]
//! already gives `/_account/*`: a save's CAS/validation stays scoped to the
//! section that actually submitted, instead of one giant form covering
//! every field at once. [`require_admin`] is the shared admin-page gate —
//! also used by [`crate::auth::web::users`] and [`crate::webui::repo_settings`],
//! which is why it lives here rather than in either of those.

mod backup;
mod external_mirrors;
mod footer;
mod mirrors_cache;
mod network;
mod oidc;

use crate::auth::web::login;
use crate::webui::{
    AppError, admin_header, effective_density, effective_locale, effective_theme, federation_ui_active, layout,
};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
pub(crate) use backup::handler_settings_backup_get;
pub(crate) use backup::handler_settings_backup_post;
pub(crate) use backup::handler_settings_backup_run_post;
pub(crate) use external_mirrors::handler_settings_external_mirrors_get;
pub(crate) use external_mirrors::handler_settings_external_mirrors_post;
pub(crate) use footer::handler_settings_footer_get;
pub(crate) use footer::handler_settings_footer_post;
use gitquarry_core::app::AppContext;
use gitquarry_core::domain::server_settings;
use gitquarry_core::storage;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::ServerSettings;
use gitquarry_i18n::web::chrome;
use maud::{Markup, html};
pub(crate) use mirrors_cache::handler_settings_mirrors_cache_get;
pub(crate) use mirrors_cache::handler_settings_mirrors_cache_post;
pub(crate) use network::handler_settings_network_get;
pub(crate) use network::handler_settings_network_post;
pub(crate) use oidc::handler_settings_oidc_get;
pub(crate) use oidc::handler_settings_oidc_post;

/// `None` if this request may proceed to render an admin page
/// (`/_settings/*`, `/_users`, a repo's "settings" tab); `Some(response)` is
/// what to return instead. When no login method is configured at all (no
/// OIDC and no user has a password), this always returns `None` — admin
/// pages stay exactly as open as they've always been. That "is anything
/// configured" question goes through [`login::login_enforced`], not
/// `password_login_available`: a backend error there must not read as
/// "nothing configured" and skip this gate entirely. Otherwise: no session
/// at all redirects to `/_login`; a real session for a non-admin user gets
/// a 403 rather than looping back to a login page that can't help them.
pub(crate) async fn require_admin(ctx: &AppContext, headers: &HeaderMap, return_to: &str) -> Option<Response> {
    let login_configured = login::login_enforced(ctx).await;
    if !login_configured {
        // First boot: no session can exist yet, so the only thing that can
        // stand in for one is the token this process printed at startup,
        // already exchanged for a grant cookie at `/_bootstrap`.
        if crate::webui::bootstrap::holds_grant(ctx, headers) {
            return None;
        }
        let locale = effective_locale(ctx, headers).await;
        return Some(
            AppError::forbidden(anyhow::anyhow!(
                "{}",
                gitquarry_i18n::shared::settings::bootstrap_grant_required(locale)
            ))
            .into_response(),
        );
    }
    match login::current_user(ctx, headers).await {
        Some(user) if user.is_admin => None,
        Some(_) => {
            let locale = effective_locale(ctx, headers).await;
            Some(
                AppError::forbidden(anyhow::anyhow!(
                    "{}",
                    gitquarry_i18n::shared::auth::account_is_not_admin(locale)
                ))
                .into_response(),
            )
        }
        None => Some(login_redirect(return_to)),
    }
}

/// Same shape as [`require_admin`], but also lets a non-admin
/// `is_federation_moderator` user through — the gate `/_peers` uses
/// (`docs/federation-binary-split-concept.md` section 6: managing linked
/// peers is a narrower delegation than full `is_admin`).
pub(crate) async fn require_admin_or_federation_moderator(
    ctx: &AppContext,
    headers: &HeaderMap,
    return_to: &str,
) -> Option<Response> {
    if !login::login_enforced(ctx).await {
        // No moderator can exist before any login does, so first boot is
        // exactly `require_admin`'s: the bootstrap grant or nothing.
        return require_admin(ctx, headers, return_to).await;
    }
    match login::current_user(ctx, headers).await {
        Some(user) if user.is_admin || user.is_federation_moderator => None,
        Some(_) => {
            let locale = effective_locale(ctx, headers).await;
            Some(
                AppError::forbidden(anyhow::anyhow!(
                    "{}",
                    gitquarry_i18n::shared::auth::account_is_not_admin_or_moderator(locale)
                ))
                .into_response(),
            )
        }
        None => Some(login_redirect(return_to)),
    }
}

fn login_redirect(return_to: &str) -> Response {
    Redirect::to(&format!("/_login?return_to={}", crate::webui::url_encode(return_to))).into_response()
}

/// `(id, href, label)` for [`settings_page`]'s sidebar — each a real
/// `/_settings/<id>` route rather than an anchor into one page: unlike the
/// old single-form layout, a save here is CAS/validated against just the
/// section it belongs to, so there's no reason left to keep them on one
/// page the way [`crate::webui::repo_settings::settings_sections`]'s
/// `?view=` split still has to (that split predates per-section routes in
/// this app and hasn't been revisited yet).
fn settings_sections(locale: gitquarry_i18n::Locale) -> [(&'static str, &'static str, String); 6] {
    use gitquarry_i18n::web::settings as t;
    [
        ("footer", "/_settings/footer", t::settings_footer_heading(locale)),
        ("network", "/_settings/network", t::settings_network_heading(locale)),
        (
            "mirrors-cache",
            "/_settings/mirrors-cache",
            t::settings_mirrors_cache_heading(locale),
        ),
        (
            "external-mirrors",
            "/_settings/external-mirrors",
            t::settings_external_mirrors_heading(locale),
        ),
        ("oidc", "/_settings/oidc", t::settings_oidc_heading(locale)),
        ("backup", "/_settings/backup", t::settings_backup_heading(locale)),
    ]
}

/// Same sidebar-plus-content shell [`crate::webui::account_settings_page`]
/// gives `/_account/*` — `content` is one section's own body, this wraps it
/// with the sidebar naming every section and highlighting `active`.
fn settings_page(active: &str, content: Markup, locale: gitquarry_i18n::Locale) -> Markup {
    let sections = settings_sections(locale);
    let title = sections
        .iter()
        .find(|(id, _, _)| *id == active)
        .map(|(_, _, label)| label.clone())
        .unwrap_or_default();
    html! {
        div class="settings-layout" {
            nav class="settings-sidebar" aria-label=(chrome::server_settings_sidebar_nav_label(locale)) {
                ul {
                    @for (id, href, label) in &sections {
                        li {
                            a class=[(active == *id).then_some("active")] aria-current=[(active == *id).then_some("page")] href=(href) { (label) }
                        }
                    }
                }
            }
            div class="settings-content" {
                h2 class="settings-title" { (title) }
                (content)
            }
        }
    }
}

pub(super) fn field(v: &Option<String>) -> &str {
    v.as_deref().unwrap_or("")
}

/// When a section takes effect once it is saved.
#[derive(Clone, Copy)]
pub(super) enum Applies {
    AtStartup,
    /// The external mirrors' hosts, read by every check of a mirror's URL, and
    /// the backup, read by every look at its schedule.
    Live,
}

/// `p.muted` above every section's own form, same "where does this go"
/// prose the old single-page layout showed once.
pub(super) fn saved_in_bucket_prose(applies: Applies, locale: gitquarry_i18n::Locale) -> Markup {
    use gitquarry_i18n::web::settings as t;
    let suffix = match applies {
        Applies::AtStartup => t::settings_saved_in_bucket_suffix(locale),
        Applies::Live => t::settings_saved_in_bucket_live_suffix(locale),
    };
    html! {
        p class="muted" {
            (t::settings_saved_in_bucket_prefix(locale)) code { ".conf/global.json" } (suffix)
        }
    }
}

pub(super) async fn render_page(
    ctx: &AppContext,
    headers: &HeaderMap,
    active: &'static str,
    content: Markup,
    locale: gitquarry_i18n::Locale,
) -> Response {
    let topnav = login::topnav(ctx, headers).await;
    let body = settings_page(active, content, locale);
    axum::response::Html(layout(
        &format!("settings-{active}"),
        &admin_header("settings", federation_ui_active(ctx), locale),
        &body.into_string(),
        &topnav,
        effective_theme(ctx, headers).await,
        effective_density(ctx, headers).await,
        locale,
    ))
    .into_response()
}

/// Async (`data-async-target="#<section>-body"`, see
/// `crate::webui::ASYNC_HEADER`'s own doc comment): a JS client's
/// `<form data-async>` never actually navigates, so there's no POST result
/// for a later F5 to warn about resubmitting.
pub(super) fn is_async(headers: &HeaderMap) -> bool {
    headers.contains_key(crate::webui::ASYNC_HEADER)
}

/// Stores a changed `section` and records it with the names of the fields that
/// differ from `before`, as `gitquarry settings` does. Returns the settings to
/// show, which are the refused ones when it was refused so the form keeps what
/// was typed, and the text of why nothing was saved.
pub(super) async fn save(
    ctx: &AppContext,
    headers: &HeaderMap,
    section: &str,
    before: &ServerSettings,
    changed: Result<ServerSettings, server_settings::Refused>,
    etag: Option<&str>,
    locale: gitquarry_i18n::Locale,
) -> Result<(ServerSettings, Result<(), String>), AppError> {
    let settings = match changed {
        Ok(settings) => settings,
        Err(refused) => return Ok((*refused.unsaved, Err(refused.error.text(locale)))),
    };
    let saved = match storage::settings::put_settings(ctx.backend().as_ref(), &settings, etag, &ctx.cipher).await? {
        Cas::Ok => {
            let fields = server_settings::changed_fields(before, &settings)?;
            if !fields.is_empty() {
                let actor = login::current_user(ctx, headers).await.map(|user| user.username);
                storage::audit::record(
                    ctx.backend().as_ref(),
                    &ctx.cipher,
                    &actor.unwrap_or_default(),
                    &format!("settings.{section}"),
                    &ctx.bucket,
                    Some(fields.join(" ")),
                )
                .await;
            }
            Ok(())
        }
        Cas::Conflict => Err(gitquarry_i18n::shared::cas_conflict(locale)),
    };
    Ok((settings, saved))
}
