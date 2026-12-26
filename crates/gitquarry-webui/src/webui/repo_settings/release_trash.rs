//! The release trash block of the mirrors tab: what a mirror's (or a
//! user's) release deletions left recoverable, with a restore button and a
//! purge button behind a typed confirmation. The records, the claims and the
//! refusals are `gitquarry_core::storage::remote`'s; nothing here decides what
//! is restorable.
//!
//! A record a restore or a purge has claimed is shown as in progress and gets
//! no button: the claim means another operation may be running, and the
//! operator command is what settles one that died halfway.

use super::{FlashOutcome, RepoConfForm};
use crate::webui::PreEscaped;
use crate::webui::{AppError, repo_link};
use anyhow::Result;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::release;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::remote::{TrashEntry, TrashId, TrashKind, TrashRefusal, TrashStatus};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::release_trash as t;
use gitquarry_mirror_external::deletion::AUDIT_RELEASE_TRASH_PURGED;
use gitquarry_wire::time::format_unix_secs;
use maud::{Html, html};

const AUDIT_RESTORED: &str = "release.trash.restore";

pub(crate) async fn fetch_release_trash(resolved: &ResolvedRepo) -> Result<Vec<TrashEntry>> {
    resolved.remote.list_release_trash(None).await
}

fn refusal_text(refusal: &TrashRefusal, locale: Locale) -> String {
    match refusal {
        TrashRefusal::NoRelease { tag } => t::refused_no_release(locale, tag),
        TrashRefusal::NoAsset { tag, filename } => t::refused_no_asset(locale, tag, filename),
        TrashRefusal::NoRecord(_) => t::refused_no_record(locale),
        TrashRefusal::NotTrashed(_) => t::refused_not_trashed(locale),
        TrashRefusal::Busy { tag } => t::refused_busy(locale, tag),
        TrashRefusal::Changed { tag } => t::refused_changed(locale, tag),
    }
}

/// Dispatches `restore_release_trash` (settings tier, as editing a release
/// is a write on the repo) and `purge_release_trash` (Owner tier, see
/// `needs_owner_tier`). The id is parsed before it can reach a bucket key,
/// and the record is read back to be sure it belongs to a release of this
/// repo, which a record id alone never proves.
pub(super) async fn save_release_trash(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    name: &str,
    form: &RepoConfForm,
    actor: &str,
    locale: Locale,
) -> Result<FlashOutcome, AppError> {
    let Ok(id) = form.trash_id.parse::<TrashId>() else {
        return Ok(FlashOutcome::Invalid(t::invalid_id(locale)));
    };
    let purging = form.action == "purge_release_trash";
    if purging && form.trash_confirm.trim() != id.as_str() {
        return Ok(FlashOutcome::Invalid(t::purge_not_confirmed(locale)));
    }
    let entries = resolved.remote.list_release_trash(None).await.map_err(AppError::from)?;
    let Some(entry) = entries.iter().find(|e| e.id == id) else {
        return Ok(FlashOutcome::Invalid(t::refused_no_record(locale)));
    };
    let tag = entry.record.meta.tag.as_str();
    if !purging && let Err(e) = release::require_unarchived(resolved, locale).await {
        return match release::Rejection::of(&e) {
            Some(refused) => Ok(FlashOutcome::Invalid(refused.to_string())),
            None => Err(AppError::from(e)),
        };
    }
    let outcome = if purging {
        resolved.remote.purge_trashed(&id).await.map(|()| Cas::Ok)
    } else {
        resolved.remote.restore_release(&id).await
    };
    match outcome {
        Ok(Cas::Ok) => {
            let action = if purging {
                AUDIT_RELEASE_TRASH_PURGED
            } else {
                AUDIT_RESTORED
            };
            gitquarry_core::storage::audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                actor,
                action,
                name,
                Some(format!("{tag} ({id})")),
            )
            .await;
            Ok(FlashOutcome::Ok(if purging {
                t::purged_flash(locale, tag)
            } else {
                t::restored_flash(locale, tag)
            }))
        }
        Ok(Cas::Conflict) => Ok(FlashOutcome::Invalid(t::restore_conflict(locale, tag))),
        Err(e) => match e.downcast_ref::<TrashRefusal>() {
            Some(refusal) => Ok(FlashOutcome::Invalid(refusal_text(refusal, locale))),
            None => Err(AppError::from(e)),
        },
    }
}

fn status_text(status: TrashStatus, locale: Locale) -> String {
    match status {
        TrashStatus::Trashed => t::status_trashed(locale),
        TrashStatus::Restored => t::status_restored(locale),
        TrashStatus::Restoring => t::status_restoring(locale),
        TrashStatus::Purging => t::status_purging(locale),
        TrashStatus::Unknown => t::status_unknown(locale),
    }
}

fn what_text(entry: &TrashEntry, locale: Locale) -> String {
    let meta = &entry.record.meta;
    match (entry.record.kind, meta.assets.first()) {
        (TrashKind::Release, _) => t::kind_release(locale, meta.assets.len()),
        (TrashKind::Asset, Some(asset)) => t::kind_asset(locale, &asset.filename),
        (TrashKind::Asset | TrashKind::Unknown, _) => t::kind_unknown(locale),
    }
}

fn cause_text(entry: &TrashEntry) -> String {
    let record = &entry.record;
    match (record.origin.is_empty(), record.reason.is_empty()) {
        (true, true) => String::new(),
        (false, true) => record.origin.clone(),
        (true, false) => record.reason.clone(),
        (false, false) => format!("{}: {}", record.origin, record.reason),
    }
}

/// The trash of the whole repo: a restored record is only history, kept
/// until it is purged, so it gets no button either. Nothing is restored into an
/// `archived` repo.
pub(super) fn render_release_trash(
    repo_name: &str,
    entries: &[TrashEntry],
    archived: bool,
    csrf: &str,
    locale: Locale,
) -> Html {
    let action_url = repo_link(repo_name, "settings", "").to_string();
    crate::webui::settings_section(
        &t::heading(locale),
        Some(&t::prose(locale)),
        html! {
            @if entries.is_empty() {
                p class="muted" { em { (t::none(locale)) } }
            } @else {
                div class="scroll-x" {
                    table class="list" {
                        tr {
                            th { (t::header_tag(locale)) }
                            th { (t::header_what(locale)) }
                            th { (t::header_by(locale)) }
                            th { (t::header_at(locale)) }
                            th { (t::header_cause(locale)) }
                            th { (t::header_status(locale)) }
                            th {}
                        }
                        @for entry in entries {
                            tr {
                                td { code { (entry.record.meta.tag) } }
                                td { (what_text(entry, locale)) }
                                td { (entry.record.deleted_by) }
                                td { (format_unix_secs(entry.record.deleted_at)) }
                                td { (cause_text(entry)) }
                                td { (status_text(entry.record.status, locale)) }
                                td {
                                    @if !archived && entry.record.status == TrashStatus::Trashed && entry.record.kind != TrashKind::Unknown {
                                        (restore_form(&action_url, csrf, &entry.id, locale))
                                    }
                                    @if matches!(entry.record.status, TrashStatus::Trashed | TrashStatus::Restored) {
                                        (purge_form(&action_url, csrf, &entry.id, locale))
                                    }
                                }
                            }
                        }
                    }
                }
            }
        },
    )
}

fn restore_form(action_url: &str, csrf: &str, id: &TrashId, locale: Locale) -> Html {
    html! {
        form method="post" action=(action_url) class="inline-form" data-confirm=(t::restore_confirm(locale)) {
            (PreEscaped(csrf))
            input type="hidden" name="conf_action" value="restore_release_trash";
            input type="hidden" name="trash_id" value=(id.as_str());
            button type="submit" { (t::restore_button(locale)) }
        }
        " "
    }
}

fn purge_form(action_url: &str, csrf: &str, id: &TrashId, locale: Locale) -> Html {
    html! {
        form method="post" action=(action_url) class="inline-form" {
            (PreEscaped(csrf))
            input type="hidden" name="conf_action" value="purge_release_trash";
            input type="hidden" name="trash_id" value=(id.as_str());
            label {
                (t::purge_confirm_label(locale)) " "
                code { (id.as_str()) } " "
                input name="trash_confirm" autocomplete="off" required size="24";
            }
            " "
            button type="submit" { (t::purge_button(locale)) }
        }
    }
}
