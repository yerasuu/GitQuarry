//! Description/visibility/archived — `<repo>/.conf/config.json`'s own
//! fields, minus `owner` (always re-derived from the repo's namespace, see
//! [`save_conf`]'s doc comment).

use super::{FlashOutcome, FormChrome, RepoConfForm};
use crate::auth::web::reauth;
use crate::webui::PreEscaped;
use crate::webui::{AppError, repo_link};
use axum::http::HeaderMap;
use gitquarry_core::domain;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::{RepoConfig, Visibility};
use maud::{Html, html};

/// `owner` is always re-derived from `name`'s own namespace segment, never
/// taken from the form — a repo living at `<namespace>/<local>` belongs to
/// whoever/whatever `<namespace>` names, full stop. This used to accept an
/// independent `owner` field (a same-cost "relabel without moving" — no
/// pack copying, unlike an actual move), but that let `RepoConfig.owner`
/// disagree with the repo's real namespace: `access::effective_permission`'s
/// namespace shortcut would still grant the namespace owner implicit
/// `Owner`-tier access regardless, while [`crate::auth::web::profile`]'s "this
/// user's repos" listing (which reads `owner` back) would silently show
/// the repo under someone else instead. Actually changing who a repo
/// belongs to means moving it to a new namespace — see
/// [`super::move_repo::move_repo`], which already keeps `owner` and the
/// namespace in lockstep. Recomputing it here on every save also self-heals
/// any repo a stale build of this form already mismatched.
///
/// Changing the visibility takes confirming who does it, and so does
/// unarchiving, which resumes the mirrors already set up; the rest doesn't.
pub(super) async fn save_conf(
    ctx: &gitquarry_core::app::AppContext,
    headers: &HeaderMap,
    resolved: &gitquarry_core::app::ResolvedRepo,
    name: &str,
    form: &RepoConfForm,
    actor: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<FlashOutcome, AppError> {
    let new_owner = domain::repo::namespace_owner(ctx, name).await?;
    let visibility = match form.visibility.as_str() {
        "limited" => Visibility::Limited,
        "private" => Visibility::Private,
        "unlisted" => Visibility::Unlisted,
        _ => Visibility::Public,
    };
    let archived = form.archived == "1";
    let is_template = form.is_template == "1";
    let description = match gitquarry_core::validate::validate_repo_description(&form.description) {
        Ok(description) => description,
        Err(e) => return Ok(FlashOutcome::Invalid(e.to_string())),
    };
    // Written over this same read, so a visibility changed or a repo archived
    // since isn't put back unconfirmed.
    let (current, etag) = resolved.remote.get_repo_config().await?;
    let unarchives = current.archived && !archived;
    let confirmed = if visibility != current.visibility || unarchives {
        match reauth::confirm_access_change(ctx, headers, &form.reauth, locale).await {
            Ok(confirmed) => confirmed,
            Err(message) => return Ok(FlashOutcome::Invalid(message)),
        }
    } else {
        reauth::Confirmed::default()
    };
    let patch = domain::repo::ConfPatch {
        description,
        owner: new_owner,
        visibility,
        archived,
        is_template,
    };
    let save = domain::repo::set_conf_over(ctx, resolved, current, etag.as_deref(), patch);
    let saved = ctx.while_allowed(resolved.remote.write_guard(), save).await?;
    confirmed
        .give_back_if(ctx, matches!(saved, Ok((Cas::Conflict, _))))
        .await;
    Ok(match saved? {
        (Cas::Ok, detail) => {
            if let Some(detail) = detail {
                gitquarry_core::storage::audit::record(
                    ctx.backend().as_ref(),
                    &ctx.cipher,
                    actor,
                    "repo.set_conf",
                    name,
                    Some(detail),
                )
                .await;
            }
            FlashOutcome::Ok(gitquarry_i18n::shared::saved_to_bucket(locale))
        }
        (Cas::Conflict, _) => FlashOutcome::Conflict,
    })
}

pub(super) fn render_repo_conf_form(
    repo_name: &str,
    config: &RepoConfig,
    current_owner: &str,
    retry: Option<&RepoConfForm>,
    forms: FormChrome<'_>,
) -> Html {
    use gitquarry_i18n::web::repo_settings as t;
    let FormChrome { csrf, confirm, locale } = forms;
    let description = retry.map_or(config.description.as_deref().unwrap_or(""), |f| f.description.as_str());
    let visibility = retry.map_or(config.visibility, |f| match f.visibility.as_str() {
        "limited" => Visibility::Limited,
        "private" => Visibility::Private,
        "unlisted" => Visibility::Unlisted,
        _ => Visibility::Public,
    });
    let archived = retry.map_or(config.archived, |f| f.archived == "1");
    let is_template = retry.map_or(config.is_template, |f| f.is_template == "1");
    html! {
        section class="card card-pad settings-section" {
        h3 { (t::repo_conf_heading(locale)) }
        p class="muted" {
            (t::repo_conf_prose_prefix(locale)) code { (repo_name) "/.conf/config.json" } (t::repo_conf_prose_suffix(locale))
        }
        form method="post" action=(repo_link(repo_name, "settings", "").to_string()) data-async data-async-target="#repo-settings-body" data-async-extra-target="#title-bar" data-confirm=(t::save_general_confirm(locale)) {
            (PreEscaped(csrf))
            div class="field" {
                label for="repo-description" { (t::field_label_description(locale)) }
                input name="description" value=(description) size="60" id="repo-description";
            }
            div class="field" {
                span class="field-label" { (t::field_label_owner(locale)) }
                @if current_owner.is_empty() { span class="muted" { (t::owner_option_none(locale)) } } @else { (current_owner) }
                " " span class="muted" { (t::owner_derived_from_namespace_hint(locale)) }
            }
            div class="field" {
                label for="repo-visibility" { (t::field_label_visibility(locale)) }
                select name="visibility" id="repo-visibility" {
                    option value="public" selected[visibility == Visibility::Public] { (t::visibility_public_option(locale)) }
                    option value="limited" selected[visibility == Visibility::Limited] { (t::visibility_limited_option(locale)) }
                    option value="private" selected[visibility == Visibility::Private] { (t::visibility_private_option(locale)) }
                    option value="unlisted" selected[visibility == Visibility::Unlisted] { (t::visibility_unlisted_option(locale)) }
                }
                " " span class="hint" { (t::visibility_unlisted_hint(locale)) }
            }
            div class="field" {
                label {
                    input type="checkbox" name="archived" value="1" checked[archived];
                    " " (t::archived_checkbox_hint(locale))
                }
            }
            div class="field" {
                label {
                    input type="checkbox" name="is_template" value="1" checked[is_template];
                    " " (t::is_template_checkbox_hint(locale))
                }
            }
            (confirm.field("repo-reauth", locale))
            p class="hint" { (t::general_confirm_hint(locale)) }
            p { button type="submit" { (t::save_button(locale)) } }
        }
        }
    }
}
