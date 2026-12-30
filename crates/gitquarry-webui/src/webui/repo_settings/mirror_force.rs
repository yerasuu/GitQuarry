//! Forced sync of a diverged mirror ref (#296): the two buttons of the
//! difference panel, the `preview_mirror_force` panel with its typed
//! confirmation, `apply_mirror_force`, and each mirror's list of forced
//! overwrites with `restore_mirror_force`. Every check, the record and the
//! audit are `gitquarry_mirror_external::force`'s; nothing here decides what
//! is overwritten.
//!
//! The preview and the apply both carry the two shas the difference panel
//! showed, so the apply overwrites exactly what the user looked at or
//! refuses.

use super::{FlashOutcome, FormChrome, RepoConfForm};
use crate::auth::web::reauth;
use crate::webui::PreEscaped;
use crate::webui::{AppError, repo_link};
use anyhow::Result;
use axum::http::HeaderMap;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::release;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::validate::short_sha;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::mirror_force as t;
use gitquarry_mirror_external::access::{ExternalMirror, OnDiverge, SyncDirection, cap_error};
use gitquarry_mirror_external::divergence::{DiffLimits, DivergenceRefused, MirrorRefName, Pins, Side};
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::force::{
    ForceConfirmation, ForceDirection, ForcePreview, ForceRefused, ForceRequest, ForceRestoreRefused,
    ForceRestoreRequest, ForcedOverwrite, ForcedStatus, apply_force, list_forced, on_former_remote, preview_force,
    remote_recovery_command, restorable, restore_overwritten,
};
use gitquarry_wire::without_contents;
use maud::{Html, html};
use std::collections::HashMap;

/// A preview just computed, rendered in the response to the click that asked
/// for it and never stored.
pub(crate) struct ShownForce {
    mirror_id: String,
    mirror_label: String,
    retention_days: u32,
    preview: ForcePreview,
}

/// Every mirror's forced overwrites, keyed by mirror id, fetched once per
/// render like `mirror_deletions::fetch_deletion_records`.
pub(crate) async fn fetch_forced_records(
    ctx: &AppContext,
    uid: &Uid,
    mirrors: &[(ExternalMirror, String)],
) -> Result<HashMap<String, Vec<ForcedOverwrite>>> {
    let mut by_mirror = HashMap::with_capacity(mirrors.len());
    for (mirror, _etag) in mirrors {
        by_mirror.insert(mirror.id.clone(), list_forced(ctx, uid, &mirror.id).await?);
    }
    Ok(by_mirror)
}

/// What a preview or apply form asked for, every field checked before
/// anything reaches the forge.
struct Request {
    ref_name: MirrorRefName,
    direction: ForceDirection,
    local: String,
    remote: String,
}

fn parse_request(form: &RepoConfForm) -> Option<Request> {
    let (local, remote) = (form.force_local_sha.as_str(), form.force_remote_sha.as_str());
    gitquarry_core::validate::validate_sha(local).ok()?;
    gitquarry_core::validate::validate_sha(remote).ok()?;
    Some(Request {
        ref_name: form.force_ref.parse().ok()?,
        direction: form.force_direction.parse().ok()?,
        local: local.to_string(),
        remote: remote.to_string(),
    })
}

fn refused_text(error: &anyhow::Error, locale: Locale) -> String {
    use gitquarry_i18n::web::mirror_diff as d;
    if let Some(refused) = error.downcast_ref::<ForceRefused>() {
        return match refused {
            ForceRefused::NotPreviewed => t::refused_not_previewed(locale),
            ForceRefused::InSync => t::refused_in_sync(locale),
            ForceRefused::NotDiverged => t::refused_not_diverged(locale),
            ForceRefused::DirectionForbids => t::refused_direction(locale),
            ForceRefused::Protected => t::refused_protected(locale),
            ForceRefused::HeadNeedsConfirmation => t::refused_head(locale),
            ForceRefused::ConfirmationMismatch => t::refused_mismatch(locale),
            ForceRefused::Capped { cap } => t::refused_capped(locale, *cap),
            ForceRefused::Policy(reason) => t::refused_policy(locale, reason),
            ForceRefused::Archived => gitquarry_i18n::shared::repo::repo_is_archived(locale),
            ForceRefused::Deleted => gitquarry_i18n::shared::repo::write_lost_repo(locale),
            ForceRefused::MirrorChanged => gitquarry_i18n::web::repo_settings::refused_mirror_changed(locale),
        };
    }
    match error.downcast_ref::<DivergenceRefused>() {
        Some(DivergenceRefused::OutOfScope) => d::refused_out_of_scope(locale),
        Some(DivergenceRefused::MissingLocal) => d::refused_missing_local(locale),
        Some(DivergenceRefused::MissingRemote) => d::refused_missing_remote(locale),
        Some(DivergenceRefused::Moved(Side::Local)) => d::refused_moved_local(locale),
        Some(DivergenceRefused::Moved(Side::Remote)) => d::refused_moved_remote(locale),
        Some(DivergenceRefused::FetchTooLarge) => d::refused_too_large(locale),
        Some(DivergenceRefused::FetchTimedOut) => d::refused_timed_out(locale),
        // Already without the mirror's token: the force redacts every error
        // it doesn't type.
        None => cap_error(&without_contents(error)),
    }
}

fn restore_refused_text(error: &anyhow::Error, locale: Locale) -> String {
    match error.downcast_ref::<ForceRestoreRefused>() {
        Some(ForceRestoreRefused::NoRecord) => t::restore_refused_no_record(locale),
        Some(ForceRestoreRefused::Moved { sha: Some(sha) }) => t::restore_refused_moved(locale, sha),
        Some(ForceRestoreRefused::Moved { sha: None }) => t::restore_refused_gone(locale),
        Some(ForceRestoreRefused::ObjectsMissing) => t::restore_refused_objects_missing(locale),
        Some(ForceRestoreRefused::Policy(reason)) => t::refused_policy(locale, reason),
        Some(ForceRestoreRefused::Archived) => gitquarry_i18n::shared::repo::repo_is_archived(locale),
        Some(ForceRestoreRefused::Deleted) => gitquarry_i18n::shared::repo::write_lost_repo(locale),
        Some(ForceRestoreRefused::MirrorChanged) => gitquarry_i18n::web::repo_settings::refused_mirror_changed(locale),
        None => cap_error(&without_contents(error)),
    }
}

/// Dispatches `preview_mirror_force`, `apply_mirror_force` and
/// `restore_mirror_force`, all Owner tier (see `needs_owner_tier`). Whoever
/// applies one confirms who they are, and a refusal shows the preview again with
/// what was typed. A restore only puts back what one overwrote.
pub(super) async fn save_force(
    ctx: &AppContext,
    headers: &HeaderMap,
    resolved: &ResolvedRepo,
    form: &RepoConfForm,
    actor: &str,
    locale: Locale,
) -> Result<(FlashOutcome, Option<ShownForce>), AppError> {
    let Some((mirror, _etag)) = domain::get(ctx, &resolved.uid, &form.mirror_id)
        .await
        .map_err(AppError::from)?
    else {
        return Err(AppError::not_found(anyhow::anyhow!("no such mirror")));
    };
    if form.action == "restore_mirror_force" {
        return Ok((restore(ctx, resolved, &mirror, form, actor, locale).await?, None));
    }
    let Some(request) = parse_request(form) else {
        return Ok((FlashOutcome::Invalid(t::invalid_request(locale)), None));
    };
    release::require_unarchived(resolved, locale).await?;
    let force = ForceRequest {
        ref_name: &request.ref_name,
        direction: request.direction,
        pins: Some(Pins {
            local: &request.local,
            remote: &request.remote,
        }),
        limits: DiffLimits::default(),
    };
    let shown = |preview| ShownForce {
        mirror_id: mirror.id.clone(),
        mirror_label: mirror.display_name(),
        retention_days: mirror
            .applied_retention_days
            .unwrap_or(gitquarry_mirror_external::access::DEFAULT_APPLIED_RETENTION_DAYS),
        preview,
    };
    if form.action == "preview_mirror_force" {
        return Ok(match preview_force(ctx, resolved, &mirror, &force).await {
            Ok(preview) => (FlashOutcome::Ok(t::previewed(locale)), Some(shown(preview))),
            Err(e) => (FlashOutcome::Invalid(refused_text(&e, locale)), None),
        });
    }
    let confirmed = match reauth::confirm_access_change(ctx, headers, &form.reauth, locale).await {
        Ok(confirmed) => confirmed,
        Err(message) => {
            // The refs may have moved, and then there is nothing left to confirm.
            let preview = preview_force(ctx, resolved, &mirror, &force).await.ok();
            return Ok((FlashOutcome::Invalid(message), preview.map(shown)));
        }
    };
    let confirmation = ForceConfirmation {
        typed_ref_name: &form.force_confirm_ref,
        confirm_head: form.force_confirm_head == "1",
    };
    Ok(
        match apply_force(ctx, resolved, &mirror, &force, confirmation, actor).await {
            Ok(_) => (
                FlashOutcome::Ok(t::forced_flash(locale, request.ref_name.as_str())),
                None,
            ),
            Err(e) => {
                // Any other error may come after the overwrite, and so may the one
                // of a side that moved: a push may have landed before it did.
                let refused = match e.downcast_ref::<DivergenceRefused>() {
                    Some(DivergenceRefused::Moved(_)) => false,
                    Some(_) => true,
                    None => e.is::<ForceRefused>(),
                };
                confirmed.give_back_if(ctx, refused).await;
                (FlashOutcome::Invalid(refused_text(&e, locale)), None)
            }
        },
    )
}

async fn restore(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    mirror: &ExternalMirror,
    form: &RepoConfForm,
    actor: &str,
    locale: Locale,
) -> Result<FlashOutcome, AppError> {
    let (Ok(side), Ok(ref_name), true) = (
        form.restore_side.parse::<Side>(),
        form.restore_ref.parse::<MirrorRefName>(),
        gitquarry_core::validate::validate_sha(&form.restore_sha).is_ok(),
    ) else {
        return Ok(FlashOutcome::Invalid(t::invalid_restore(locale)));
    };
    release::require_unarchived(resolved, locale).await?;
    let request = ForceRestoreRequest {
        side,
        ref_name: ref_name.as_str(),
        overwritten_sha: &form.restore_sha,
    };
    Ok(match restore_overwritten(ctx, resolved, mirror, request, actor).await {
        Ok(plan) if plan.already_there => FlashOutcome::Ok(t::restored_already_flash(locale, ref_name.as_str())),
        Ok(_) => FlashOutcome::Ok(t::restored_flash(locale, ref_name.as_str())),
        Err(e) => FlashOutcome::Invalid(restore_refused_text(&e, locale)),
    })
}

fn on_diverge_label(level: OnDiverge, locale: Locale) -> String {
    use gitquarry_i18n::web::repo_settings as r;
    match level {
        OnDiverge::Manual => r::on_diverge_manual_option(locale),
        OnDiverge::LocalWins => r::on_diverge_local_wins_option(locale),
        OnDiverge::RemoteWins => r::on_diverge_remote_wins_option(locale),
        OnDiverge::NewestWins => r::on_diverge_newest_wins_option(locale),
    }
}

fn side_label(side: Side, locale: Locale) -> String {
    use gitquarry_i18n::web::mirror_diff as d;
    match side {
        Side::Local => d::side_local(locale),
        Side::Remote => d::side_remote(locale),
    }
}

/// The buttons under a difference panel: one per side the mirror's direction
/// can write, each opening the preview of overwriting that side. An archived
/// repo is offered neither.
pub(super) fn force_buttons(
    action_url: &str,
    csrf: &str,
    mirror_id: &str,
    direction: SyncDirection,
    archived: bool,
    (ref_name, local, remote): (&str, &str, &str),
    locale: Locale,
) -> Html {
    let offered = [
        (
            ForceDirection::LocalWins,
            direction.allows_push(),
            t::local_wins_button(locale),
        ),
        (
            ForceDirection::RemoteWins,
            direction.allows_pull(),
            t::remote_wins_button(locale),
        ),
    ];
    html! {
        @if !archived { p {
            @for (force, allowed, label) in offered {
                @if allowed {
                    form method="post" action=(action_url) class="inline-form" {
                        (PreEscaped(csrf))
                        input type="hidden" name="conf_action" value="preview_mirror_force";
                        input type="hidden" name="mirror_id" value=(mirror_id);
                        input type="hidden" name="force_ref" value=(ref_name);
                        input type="hidden" name="force_direction" value=(force.as_str());
                        input type="hidden" name="force_local_sha" value=(local);
                        input type="hidden" name="force_remote_sha" value=(remote);
                        button type="submit" class="danger" { (label) }
                    }
                    " "
                }
            }
        } }
    }
}

/// The preview with its confirmation, above the mirrors list. Commit
/// subjects and names come from either side and are escaped by maud. `retry` is
/// a refused `apply_mirror_force`.
pub(super) fn render_panel(
    repo_name: &str,
    shown: &ShownForce,
    retry: Option<&RepoConfForm>,
    forms: FormChrome<'_>,
) -> Html {
    let FormChrome { csrf, confirm, locale } = forms;
    let action_url = repo_link(repo_name, "settings", "").to_string();
    let preview = &shown.preview;
    let d = &preview.divergence;
    let overwritten = preview.direction.overwritten();
    let written = match overwritten {
        Side::Local => Side::Remote,
        Side::Remote => Side::Local,
    };
    html! {
        div class="mirror-diff" id="mirror-force" {
            h4 { (t::heading(locale, &d.ref_name, &shown.mirror_label)) }
            p class="hint" { (t::prose(locale, shown.retention_days)) }
            p { strong {
                (match preview.direction {
                    ForceDirection::LocalWins => t::direction_local_wins(locale),
                    ForceDirection::RemoteWins => t::direction_remote_wins(locale),
                })
            } }
            div class="scroll-x" {
                table class="list" {
                    tr {
                        th { (t::overwritten_label(locale)) }
                        td { (side_label(overwritten, locale)) }
                        td { code { (preview.overwritten_sha()) } }
                    }
                    tr {
                        th { (t::written_label(locale)) }
                        td { (side_label(written, locale)) }
                        td { code { (preview.written_sha()) } }
                    }
                }
            }
            @match preview.lost_commits() {
                None => p class="muted" { (t::not_comparable(locale)) },
                Some(page) if page.total == 0 => p class="muted" { (t::lost_none(locale)) },
                Some(page) => {
                    h6 { (t::lost_heading(locale, page.total)) }
                    div class="scroll-x" {
                        table class="list" {
                            @for commit in &page.commits {
                                tr {
                                    td { code { (short_sha(&commit.sha)) } }
                                    td { (commit.author) }
                                    td { (commit.subject) }
                                }
                            }
                        }
                    }
                    @let more = page.total.saturating_sub(page.commits.len() as u64);
                    @if more > 0 { p class="muted" { (t::lost_more(locale, more)) } }
                }
            }
            form method="post" action=(&action_url) {
                (PreEscaped(csrf))
                input type="hidden" name="conf_action" value="apply_mirror_force";
                input type="hidden" name="mirror_id" value=(shown.mirror_id);
                input type="hidden" name="force_ref" value=(d.ref_name);
                input type="hidden" name="force_direction" value=(preview.direction.as_str());
                input type="hidden" name="force_local_sha" value=(d.local.sha);
                input type="hidden" name="force_remote_sha" value=(d.remote.sha);
                @if preview.is_head {
                    p class="flash-err" { (t::head_warning(locale)) }
                    label {
                        input type="checkbox" name="force_confirm_head" value="1" checked[retry.is_some_and(|f| f.force_confirm_head == "1")];
                        " " (t::head_checkbox(locale))
                    }
                }
                label {
                    (t::type_ref_label(locale, &d.ref_name)) " "
                    input type="text" name="force_confirm_ref" autocomplete="off" required value=[retry.map(|f| &f.force_confirm_ref)];
                }
                (confirm.field(&format!("force-{}-{}-reauth", shown.mirror_id, d.ref_name), locale))
                button type="submit" class="danger" { (t::confirm_button(locale)) }
            }
        }
    }
}

/// One mirror's list of forced overwrites, each restorable one with its
/// button and, for the remote side, the command that does it by hand.
pub(super) fn render_records(
    repo_name: &str,
    mirror: &ExternalMirror,
    records: &[ForcedOverwrite],
    archived: bool,
    csrf: &str,
    locale: Locale,
) -> Html {
    let action_url = repo_link(repo_name, "settings", "").to_string();
    html! {
        div class="mirror-deletions" {
            h5 { (t::records_heading(locale)) }
            @if records.is_empty() {
                p class="muted" { em { (t::records_none(locale)) } }
            } @else {
                div class="scroll-x" {
                table class="list" {
                    tr {
                        th { (t::header_ref(locale)) }
                        th { (t::header_side(locale)) }
                        th { (t::header_shas(locale)) }
                        th { (t::header_at(locale)) }
                        th { (t::header_by(locale)) }
                        th {}
                    }
                    @for record in records.iter().rev() {
                        tr {
                            td { code { (record.ref_name) } }
                            td { (side_label(record.side, locale)) }
                            td { code { (short_sha(&record.overwritten_sha)) } " → " code { (short_sha(&record.written_sha)) } }
                            td { (record.created_at) }
                            td {
                                (record.forced_by)
                                @if let Some(level) = record.policy {
                                    " " span class="muted" { "(" (t::forced_by_policy(locale, &on_diverge_label(level, locale))) ")" }
                                }
                            }
                            td {
                                @if restorable(mirror, record) && !archived {
                                    form method="post" action=(&action_url) class="inline-form" {
                                        (PreEscaped(csrf))
                                        input type="hidden" name="conf_action" value="restore_mirror_force";
                                        input type="hidden" name="mirror_id" value=(mirror.id);
                                        input type="hidden" name="restore_side" value=(record.side.as_str());
                                        input type="hidden" name="restore_ref" value=(record.ref_name);
                                        input type="hidden" name="restore_sha" value=(record.overwritten_sha);
                                        button type="submit" { (t::restore_button(locale)) }
                                    }
                                    @if let Some(command) = remote_recovery_command(mirror, record) {
                                        br;
                                        span class="muted" { (t::recovery_hint(locale)) } " "
                                        code { (command) }
                                    }
                                } @else if record.status == ForcedStatus::Restored {
                                    span class="muted" { (t::restored_label(locale, record.restored_by.as_deref().unwrap_or(""))) }
                                } @else if on_former_remote(mirror, record) {
                                    span class="muted" { (t::former_remote_label(locale)) }
                                } @else if !restorable(mirror, record) {
                                    span class="muted" { (t::expired_label(locale)) }
                                }
                            }
                        }
                    }
                }
                }
            }
        }
    }
}
