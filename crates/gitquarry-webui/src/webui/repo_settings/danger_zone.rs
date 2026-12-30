//! Deleting the repo — and, while it's still within its grace window
//! (`domain::repo::DELETE_GRACE_SECS`), restoring it or purging it at once.
//!
//! Each takes confirming who does it, last of all, since that spends a 2FA
//! code. What it writes goes over the config read before asking, so it only
//! happens to the repo as it was then.

use super::{FlashOutcome, FormChrome, RepoConfForm};
use crate::auth::web::reauth;
use crate::webui::{AppError, PreEscaped, repo_link};
use axum::http::HeaderMap;
use gitquarry_core::storage::Cas;
use gitquarry_wire::without_contents;
use maud::{Html, html};

/// `None` once `form` names the repo in full; otherwise the refusal.
fn misnamed(form: &RepoConfForm, name: &str, locale: gitquarry_i18n::Locale) -> Option<FlashOutcome> {
    (form.confirm_name.trim() != name).then(|| {
        FlashOutcome::Invalid(gitquarry_i18n::shared::repo::type_name_to_confirm_deletion(
            locale, name,
        ))
    })
}

/// Deletes the repo, once whoever does it types its name and confirms who they
/// are. `Ok(Err(_))` is a refusal, which leaves the repo as it was.
pub(super) async fn delete_repo(
    ctx: &gitquarry_core::app::AppContext,
    headers: &HeaderMap,
    resolved: &gitquarry_core::app::ResolvedRepo,
    name: &str,
    form: &RepoConfForm,
    actor: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Result<(), FlashOutcome>, AppError> {
    if let Some(refused) = misnamed(form, name, locale) {
        return Ok(Err(refused));
    }
    let (current, etag) = resolved.remote.get_repo_config().await?;
    if current.deleted_at.is_some() {
        return Ok(Err(FlashOutcome::Invalid(
            gitquarry_i18n::shared::repo::repo_is_deleted(locale, name),
        )));
    }
    let Some(etag) = etag else {
        return Ok(Err(FlashOutcome::Conflict));
    };
    let confirmed = match reauth::confirm_access_change(ctx, headers, &form.reauth, locale).await {
        Ok(confirmed) => confirmed,
        Err(message) => return Ok(Err(FlashOutcome::Invalid(message))),
    };
    let delete = gitquarry_core::domain::repo::delete_over(ctx, resolved, current, &etag);
    let deleted = ctx.while_allowed(resolved.remote.write_guard(), delete).await?;
    confirmed.give_back_on_conflict(ctx, &deleted).await;
    match deleted? {
        Cas::Conflict => return Ok(Err(FlashOutcome::Conflict)),
        Cas::Ok => {}
    }
    gitquarry_core::storage::audit::record(ctx.backend().as_ref(), &ctx.cipher, actor, "repo.delete", name, None).await;
    Ok(Ok(()))
}

/// Wipes a deleted repo for good, under the same terms as [`delete_repo`].
///
/// Audited before the wipe too, as `gitquarry repos purge` does: a wipe that
/// fails half-way or a process killed during one still leaves a record that it
/// began. A refusal leaves none, except for a repo that changed while it was
/// being confirmed.
pub(super) async fn purge_repo(
    ctx: &gitquarry_core::app::AppContext,
    headers: &HeaderMap,
    resolved: &gitquarry_core::app::ResolvedRepo,
    name: &str,
    form: &RepoConfForm,
    actor: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Result<(), FlashOutcome>, AppError> {
    if let Some(refused) = misnamed(form, name, locale) {
        return Ok(Err(refused));
    }
    let (current, etag) = resolved.remote.get_repo_config().await?;
    if current.deleted_at.is_none() {
        return Ok(Err(FlashOutcome::Invalid(
            gitquarry_i18n::shared::repo::repo_not_deleted(locale, name),
        )));
    }
    let Some(etag) = etag else {
        return Ok(Err(FlashOutcome::Conflict));
    };
    let confirmed = match reauth::confirm_access_change(ctx, headers, &form.reauth, locale).await {
        Ok(confirmed) => confirmed,
        Err(message) => return Ok(Err(FlashOutcome::Invalid(message))),
    };
    let backend = ctx.backend();
    let audit = |action: &'static str, detail: String| {
        gitquarry_core::storage::audit::record(backend.as_ref(), &ctx.cipher, actor, action, name, Some(detail))
    };
    let plan = format!("uid={}", resolved.uid);
    audit("repo.purge.start", plan.clone()).await;
    let purge = gitquarry_core::domain::repo::purge_over(ctx, resolved, name, &etag);
    let purged = ctx.while_allowed(resolved.remote.write_guard(), purge).await;
    match purged.unwrap_or_else(|lost| Err(lost.into())) {
        Ok(Cas::Ok) => {
            audit("repo.purge", plan).await;
            Ok(Ok(()))
        }
        Ok(Cas::Conflict) => {
            confirmed.give_back(ctx).await;
            audit("repo.purge.failed", format!("{plan} error=the repo changed meanwhile")).await;
            Ok(Err(FlashOutcome::Conflict))
        }
        Err(e) => {
            audit("repo.purge.failed", format!("{plan} error={}", without_contents(&e))).await;
            Err(e.into())
        }
    }
}

/// Restores the repo, once whoever does it confirms who they are: the mirrors
/// and webhooks it had resume, and a public one can be read by anyone again.
/// `Ok(Err(_))` is a refusal, which leaves the repo deleted.
pub(super) async fn restore_repo(
    ctx: &gitquarry_core::app::AppContext,
    headers: &HeaderMap,
    resolved: &gitquarry_core::app::ResolvedRepo,
    name: &str,
    form: &RepoConfForm,
    actor: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<Result<(), FlashOutcome>, AppError> {
    let (current, etag) = resolved.remote.get_repo_config().await?;
    if current.deleted_at.is_none() {
        return Ok(Err(FlashOutcome::Invalid(
            gitquarry_i18n::shared::repo::repo_not_deleted(locale, name),
        )));
    }
    if current.purge_started_at.is_some() {
        return Ok(Err(FlashOutcome::Invalid(
            gitquarry_i18n::shared::repo::repo_being_purged(locale, name),
        )));
    }
    let Some(etag) = etag else {
        return Ok(Err(FlashOutcome::Conflict));
    };
    let confirmed = match reauth::confirm_access_change(ctx, headers, &form.reauth, locale).await {
        Ok(confirmed) => confirmed,
        Err(message) => return Ok(Err(FlashOutcome::Invalid(message))),
    };
    let restore = gitquarry_core::domain::repo::restore_over(ctx, resolved, current, &etag);
    let restored = ctx.while_allowed(resolved.remote.write_guard(), restore).await?;
    confirmed.give_back_on_conflict(ctx, &restored).await;
    match restored? {
        Cas::Conflict => return Ok(Err(FlashOutcome::Conflict)),
        Cas::Ok => {}
    }
    gitquarry_core::storage::audit::record(ctx.backend().as_ref(), &ctx.cipher, actor, "repo.restore", name, None)
        .await;
    Ok(Ok(()))
}

/// `deleted_at` set means `domain::repo::delete` already ran and the repo
/// is sitting in its grace window — show the restore action instead of the
/// delete form (deleting an already-deleted repo isn't a request that
/// makes sense, `domain::repo::delete` rejects it anyway).
///
/// `retry_delete`/`retry_purge`: `Some(&form)` only when that specific
/// action just got rejected — without this,
/// the failed submit re-renders the page with the modal back to its default
/// `hidden` state and the typed name gone, so the user has to reopen the
/// modal AND retype the name from scratch just to see what they got wrong.
pub(super) fn render_delete_repo_form(
    repo_name: &str,
    deleted_at: Option<u64>,
    may_purge: bool,
    retry_delete: Option<&RepoConfForm>,
    retry_purge: Option<&RepoConfForm>,
    forms: FormChrome<'_>,
) -> Html {
    match deleted_at {
        Some(deleted_at) => render_restore_repo_form(repo_name, deleted_at, may_purge, retry_purge, forms),
        None => render_delete_form(repo_name, retry_delete, forms),
    }
}

/// Irreversible: [`delete_repo`] refuses unless `confirm_name` matches
/// `repo_name` exactly, so the only way this fires is typing the full name out. Not actually irreversible anymore in
/// itself (see [`render_restore_repo_form`]) — the wording still calls it
/// that because from here it looks that way, and the grace window is a
/// safety net, not a feature to advertise as an escape hatch.
///
/// Sits inside a `styler` modal (`#delete-repo-modal`) now — the form
/// itself and what it asks for work without it; the modal is a second, independent layer on top
/// (can't even see the confirm field without a deliberate click first),
/// not a replacement for the first one. `data-modal-open`/`data-modal-close`
/// need no glue JS — `styler`'s `modal.js` is markup/attribute-driven and
/// never touches `form`/`submit` at all, confirmed by reading it in full.
fn render_delete_form(repo_name: &str, retry: Option<&RepoConfForm>, forms: FormChrome<'_>) -> Html {
    use gitquarry_i18n::web::repo_settings as t;
    let FormChrome { csrf, confirm, locale } = forms;
    let confirm_name = retry.map_or("", |f| f.confirm_name.as_str());
    html! {
        section class="card card-pad settings-section" {
        h3 { (t::delete_repo_label(locale)) }
        p class="muted" {
            (t::delete_repo_prose_intro(locale)) code { "refs.json" } ", " code { ".conf/config.json" }
            (t::delete_repo_prose_pack_note(locale))
        }
        button type="button" class="btn danger" data-modal-open="#delete-repo-modal" { (t::delete_repo_label(locale)) }
        div class="modal-backdrop" id="delete-repo-modal" hidden[retry.is_none()] {
            div class="modal" {
                div class="modal-header" {
                    div class="modal-title" { (t::delete_repo_label(locale)) }
                    span class="close" data-modal-close aria-label=(gitquarry_i18n::shared::cancel_button(locale)) { "×" }
                }
                p class="muted" {
                    (t::type_full_name_prefix(locale)) code { (repo_name) } (t::to_confirm_suffix(locale))
                }
                form method="post" action=(repo_link(repo_name, "settings", "").to_string()) {
                    (PreEscaped(csrf))
                    input type="hidden" name="conf_action" value="delete_repo";
                    input name="confirm_name" value=(confirm_name) required size="40" placeholder=(repo_name);
                    (confirm.field("delete-reauth", locale))
                    div class="modal-footer" {
                        button type="button" class="secondary" data-modal-close { (gitquarry_i18n::shared::cancel_button(locale)) }
                        button type="submit" class="danger" { (t::delete_repo_label(locale)) }
                    }
                }
            }
        }
        }
    }
}

/// `deleted_at` is unix seconds — `domain::repo::grace_seconds_remaining`
/// turns that into how long is actually left, rounded up to whole days so
/// "less than a day left" still reads as `1`, not `0`.
///
/// `may_purge` also offers "force purge now", labelled as the admins' own: an
/// owner opens this tab too, for the restore. The POST side checks
/// `User::is_admin` itself (`require_repo_authority`), so this button missing is
/// never the only thing standing between a non-admin and an immediate purge.
fn render_restore_repo_form(
    repo_name: &str,
    deleted_at: u64,
    may_purge: bool,
    retry: Option<&RepoConfForm>,
    forms: FormChrome<'_>,
) -> Html {
    use gitquarry_i18n::web::repo_settings as t;
    let FormChrome { csrf, confirm, locale } = forms;
    let days_left = gitquarry_core::domain::repo::grace_seconds_remaining(deleted_at).div_ceil(86_400);
    let confirm_name = retry.map_or("", |f| f.confirm_name.as_str());
    html! {
        section class="card card-pad settings-section" {
        h3 { (t::restore_repo_label(locale)) }
        p class="muted" { (t::deleted_repo_notice(locale, days_left)) }
        form method="post" action=(repo_link(repo_name, "settings", "").to_string()) {
            (PreEscaped(csrf))
            input type="hidden" name="conf_action" value="restore_repo";
            (confirm.field("restore-reauth", locale))
            p class="hint" { (t::restore_repo_hint(locale)) }
            p { button type="submit" { (t::restore_repo_label(locale)) } }
        }
        @if may_purge {
            h3 { (t::force_purge_label(locale)) }
            p class="muted" { (t::force_purge_prose(locale)) }
            button type="button" class="btn danger" data-modal-open="#purge-repo-modal" { (t::force_purge_label(locale)) }
            div class="modal-backdrop" id="purge-repo-modal" hidden[retry.is_none()] {
                div class="modal" {
                    div class="modal-header" {
                        div class="modal-title" { (t::force_purge_label(locale)) }
                        span class="close" data-modal-close aria-label=(gitquarry_i18n::shared::cancel_button(locale)) { "×" }
                    }
                    p class="muted" {
                        (t::type_full_name_prefix(locale)) code { (repo_name) } (t::to_confirm_suffix(locale))
                    }
                    form method="post" action=(repo_link(repo_name, "settings", "").to_string()) {
                        (PreEscaped(csrf))
                        input type="hidden" name="conf_action" value="purge_repo";
                        input name="confirm_name" value=(confirm_name) required size="40" placeholder=(repo_name);
                        (confirm.field("purge-reauth", locale))
                        div class="modal-footer" {
                            button type="button" class="secondary" data-modal-close { (gitquarry_i18n::shared::cancel_button(locale)) }
                            button type="submit" class="danger" { (t::force_purge_label(locale)) }
                        }
                    }
                }
            }
        }
        }
    }
}
