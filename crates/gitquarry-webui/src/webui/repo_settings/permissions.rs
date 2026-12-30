//! Per-user ssh:// access grid for one repo — a Pijul-Nest-style grid,
//! adapted to what git actually has: no discussions/channels/tags, no
//! "everybody" row (ssh:// always requires an authorized pubkey), just the
//! five [`Permission`] tiers per user.

use super::{FlashOutcome, RepoConfForm};
use crate::auth::web::reauth;
use crate::webui::PreEscaped;
use crate::webui::guards::session_guard;
use crate::webui::{AppError, repo_link};
use axum::http::HeaderMap;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::user::check_named_user;
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_core::domain;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::remote::{AccessLost, WriteGuard};
use maud::{Html, html};
use std::sync::Arc;

/// Sets (or clears) one user's explicit `Permission` for `name`, leaving
/// every other repo in their `repos` map and every other user untouched —
/// unlike `/_users`' `set_repos`, which replaces a user's whole map from a
/// comma-separated field, this only ever touches the one (user, repo) cell
/// the submitted row represents.
///
/// Whoever does it confirms who they are, also to clear one: that may have been
/// what kept the user below their default permission.
pub(super) async fn save_perm(
    ctx: &Arc<AppContext>,
    headers: &HeaderMap,
    resolved: &ResolvedRepo,
    name: &str,
    form: &RepoConfForm,
    me: Option<&User>,
    locale: gitquarry_i18n::Locale,
) -> Result<FlashOutcome, AppError> {
    let perm = match form.perm.as_str() {
        "guest" => Some(Permission::Guest),
        "reporter" => Some(Permission::Reporter),
        "developer" => Some(Permission::Developer),
        "maintainer" => Some(Permission::Maintainer),
        "owner" => Some(Permission::Owner),
        "none" => None,
        other => {
            return Ok(FlashOutcome::Invalid(gitquarry_i18n::shared::auth::invalid_permission(
                locale, other,
            )));
        }
    };
    // `None` is the bootstrap-grant holder, who acts as the operator.
    if let Some(me) = me {
        // Ahead of the tier check below, whose refusal also tells that the
        // account exists.
        if let Err(e) = check_named_user(ctx, me, &form.username, locale).await {
            return Ok(FlashOutcome::Invalid(e.to_string()));
        }
        if holds_owner_managed_tier(ctx, name, &form.username).await?
            && !access::can_manage_repo_members_for(ctx.backend().as_ref(), &ctx.cipher, &me.username, name).await?
        {
            return Err(AppError::forbidden(anyhow::anyhow!(
                "{}",
                gitquarry_i18n::shared::repo::insufficient_repo_permission(locale)
            )));
        }
    }
    let confirmed = match reauth::confirm_access_change(ctx, headers, &form.reauth, locale).await {
        Ok(confirmed) => confirmed,
        Err(message) => return Ok(FlashOutcome::Invalid(message)),
    };
    let guard = me.map(|me| permission_guard(ctx, headers, me, resolved, &form.username));
    let set = domain::repo::set_permission(ctx, &resolved.uid, &form.username, perm, locale);
    let set = ctx.while_allowed(guard.as_ref(), set).await?;
    confirmed.give_back_on_conflict(ctx, &set).await;
    let cas = match set {
        Ok(cas) => cas,
        Err(e) => return Ok(FlashOutcome::Invalid(e.to_string())),
    };
    Ok(match cas {
        Cas::Ok => {
            gitquarry_core::storage::audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                me.map_or("", |u| u.username.as_str()),
                "repo.set_perm",
                name,
                Some(format!("{}: {}", form.username, form.perm)),
            )
            .await;
            FlashOutcome::Ok(gitquarry_i18n::web::repo_settings::permission_saved(locale))
        }
        Cas::Conflict => FlashOutcome::Conflict,
    })
}

/// `resolved`'s own guard, and that `username` hasn't come to hold a tier that
/// `me` may not change.
fn permission_guard(
    ctx: &Arc<AppContext>,
    headers: &HeaderMap,
    me: &User,
    resolved: &ResolvedRepo,
    username: &str,
) -> WriteGuard {
    let about = Arc::new((
        resolved.remote.write_guard().cloned(),
        resolved.uid.clone(),
        username.to_owned(),
    ));
    session_guard(ctx, headers, me, move |ctx, me| {
        let about = Arc::clone(&about);
        async move {
            let (repo_guard, uid, username) = about.as_ref();
            if let Some(repo_guard) = repo_guard {
                repo_guard.check().await?;
            }
            let (config, _etag) = ctx
                .remote_for_uid(uid)
                .find_repo_config()
                .await?
                .ok_or(AccessLost::Repo)?;
            let (backend, repo) = (ctx.backend(), &config.full_name);
            if holds_owner_managed_tier(&ctx, repo, username).await?
                && !access::can_manage_repo_members_for(backend.as_ref(), &ctx.cipher, &me.username, repo).await?
            {
                return Err(AccessLost::Permission.into());
            }
            Ok(())
        }
    })
}

/// Whether `username` already holds `Maintainer`+ on `repo`, which only an
/// `Owner` may change. `super::needs_owner_tier` only sees the *new* tier, so
/// without this a `Maintainer` could demote or strip an `Owner` by submitting
/// a lower one.
async fn holds_owner_managed_tier(ctx: &AppContext, repo: &str, username: &str) -> anyhow::Result<bool> {
    let current = access::effective_permission_for(ctx.backend().as_ref(), &ctx.cipher, username, repo).await?;
    Ok(current >= Some(Permission::Maintainer))
}

/// Same tier names as the radio labels in [`render_perm_grid`], just as
/// plain text for the pill badge next to each granted user's name.
fn permission_tier_label(perm: Permission, locale: gitquarry_i18n::Locale) -> String {
    use gitquarry_i18n::web::repo_settings as t;
    match perm {
        Permission::Guest => t::radio_guest_label(locale),
        Permission::Reporter => t::radio_reporter_label(locale),
        Permission::Developer => t::radio_developer_label(locale),
        Permission::Maintainer => t::radio_maintainer_label(locale),
        Permission::Owner => t::radio_owner_label(locale),
    }
}

/// The value of `perm` for `perm` in the forms of the grid, as [`save_perm`]
/// reads it.
fn permission_value(perm: Permission) -> &'static str {
    match perm {
        Permission::Guest => "guest",
        Permission::Reporter => "reporter",
        Permission::Developer => "developer",
        Permission::Maintainer => "maintainer",
        Permission::Owner => "owner",
    }
}

/// Per-user ssh:// access for this one repo — independent of `visibility`
/// (which only gates git:// and the web UI, both identity-less transports).
/// Each row is its own tiny form (same pattern Pijul Nest's permission grid
/// uses): picking a radio and hitting "save" submits just that (user, repo)
/// cell, nothing else. `granted`: every user with an explicit `Permission`
/// on this repo — from `access::list_repo_permissions` (an index scoped to
/// this one repo), not every user in the bucket like the owner-transfer/
/// move-repo dropdowns on the same page still need. A user not in `granted`
/// can still get access via the "add" form below by typing their username
/// directly: this grid only ever needs to *display* the (typically small)
/// set of people who already have something, not offer a row per bucket
/// user to toggle.
pub(super) fn render_perm_grid(
    repo_name: &str,
    granted: &[(User, Permission)],
    csrf: &str,
    confirm: &reauth::Control,
    retry: Option<&RepoConfForm>,
    locale: gitquarry_i18n::Locale,
) -> Html {
    use gitquarry_i18n::web::repo_settings as t;
    html! {
        section class="card card-pad settings-section" {
        h3 { (t::perm_grid_heading(locale)) }
        p class="muted" {
            (t::perm_grid_prose_1(locale)) code { "*" } (t::perm_grid_prose_2(locale))
            a href="/_users" { "/_users" } (t::perm_grid_prose_3(locale))
        }
        (render_perm_grid_fragment(repo_name, granted, csrf, confirm, retry, locale))
        }
    }
}

/// The grid + add-access form alone, wrapped in a stable `id` so `set_perm`
/// can swap just this fragment (`data-async-target="#perm-grid"`, see
/// `crate::webui::ASYNC_HEADER`'s own doc comment) instead of re-rendering
/// the whole settings page. `retry` is a refused `set_perm`, shown as it was
/// filled in: in the row of its user, or in the add-access form.
pub(super) fn render_perm_grid_fragment(
    repo_name: &str,
    granted: &[(User, Permission)],
    csrf: &str,
    confirm: &reauth::Control,
    retry: Option<&RepoConfForm>,
    locale: gitquarry_i18n::Locale,
) -> Html {
    use gitquarry_i18n::web::repo_settings as t;
    let adding = retry.filter(|form| !granted.iter().any(|(user, _)| user.username == form.username));
    let new_tier = adding.map_or("reporter", |form| form.perm.as_str());
    html! {
        div id="perm-grid" {
        @if granted.is_empty() {
            p { em { (t::no_explicit_permissions_hint(locale)) } }
        } @else {
            div class="scroll-x" {
            table class="list" {
                tr { th { (t::table_header_user(locale)) } th { (t::table_header_access(locale)) } }
                @for (user, current) in granted {
                    @let picked = retry
                        .filter(|form| form.username == user.username)
                        .map_or(permission_value(*current), |form| form.perm.as_str());
                    tr {
                        td {
                            (crate::webui::identicon::account_avatar(&user.username, user.avatar_content_type.as_deref()))
                            (user.username)
                            " " span class=(crate::webui::permission_badge_class(*current)) { (permission_tier_label(*current, locale)) }
                            @if user.is_admin {
                                // Same "admin" badge text already cataloged for
                                // `auth::web::users`'s own permission table — reused
                                // here rather than duplicated verbatim.
                                " " span class="badge accent" { (gitquarry_i18n::web::auth::users::admin_label(locale)) }
                            }
                        }
                        td {
                            form method="post" action=(repo_link(repo_name, "settings", "").to_string()) class="inline-form" data-async data-async-target="#perm-grid" data-confirm=(t::change_perm_confirm(locale, &user.username)) {
                                (PreEscaped(csrf))
                                input type="hidden" name="conf_action" value="set_perm";
                                input type="hidden" name="username" value=(user.username);
                                span class="radio-group" {
                                    label {
                                        // Checked only in a refused form: `granted`
                                        // only ever lists rows with a real current
                                        // permission, so "none" is always the
                                        // change, never the starting state.
                                        input type="radio" name="perm" value="none" checked[picked == "none"];
                                        " " (t::radio_none_label(locale))
                                    }
                                    label {
                                        input type="radio" name="perm" value="guest" checked[picked == "guest"];
                                        " " (t::radio_guest_label(locale))
                                    }
                                    label {
                                        input type="radio" name="perm" value="reporter" checked[picked == "reporter"];
                                        " " (t::radio_reporter_label(locale))
                                    }
                                    label {
                                        input type="radio" name="perm" value="developer" checked[picked == "developer"];
                                        " " (t::radio_developer_label(locale))
                                    }
                                    label {
                                        input type="radio" name="perm" value="maintainer" checked[picked == "maintainer"];
                                        " " (t::radio_maintainer_label(locale))
                                    }
                                    label {
                                        input type="radio" name="perm" value="owner" checked[picked == "owner"];
                                        " " (t::radio_owner_label(locale))
                                    }
                                }
                                (confirm.inline(locale))
                                button type="submit" { (t::save_button(locale)) }
                            }
                        }
                    }
                }
            }
            }
        }
        h4 { (t::add_access_heading(locale)) }
        form method="post" action=(repo_link(repo_name, "settings", "").to_string()) data-async data-async-target="#perm-grid" {
            (PreEscaped(csrf))
            input type="hidden" name="conf_action" value="set_perm";
            input type="text" name="username" required value=[adding.map(|form| &form.username)] placeholder=(t::username_placeholder(locale));
            span class="radio-group" {
                label { input type="radio" name="perm" value="guest" checked[new_tier == "guest"]; " " (t::radio_guest_label(locale)) }
                label { input type="radio" name="perm" value="reporter" checked[new_tier == "reporter"]; " " (t::radio_reporter_label(locale)) }
                label { input type="radio" name="perm" value="developer" checked[new_tier == "developer"]; " " (t::radio_developer_label(locale)) }
                label { input type="radio" name="perm" value="maintainer" checked[new_tier == "maintainer"]; " " (t::radio_maintainer_label(locale)) }
                label { input type="radio" name="perm" value="owner" checked[new_tier == "owner"]; " " (t::radio_owner_label(locale)) }
            }
            (confirm.inline(locale))
            button type="submit" { (t::add_button(locale)) }
        }
        }
    }
}
