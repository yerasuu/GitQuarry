//! `/_settings/backup`: the schedule and destination form, the run reports and the button that starts one.
//!
//! A backup takes the whole bucket to its destination, and what is backed up,
//! how often and for how long decides whether there is anything to go back to.
//! So whoever changes any of it, or starts a run, confirms who they are.

use super::{Applies, field, is_async, render_page, require_admin, save, saved_in_bucket_prose};
use crate::auth::web::reauth;
use crate::webui::PreEscaped;
use crate::webui::repo::relative_time_ago;
use crate::webui::{
    AppError, Flash, State_, csrf_field, effective_locale, non_empty, render_flash, require_csrf, settings_section,
};
use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use gitquarry_core::app::AppContext;
use gitquarry_core::backup::inventory::Selection;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::backup::report::{self, BackupRun, Outcome, Trigger};
use gitquarry_core::backup::schedule;
use gitquarry_core::domain::server_settings;
use gitquarry_core::storage;
use gitquarry_core::storage::entities::ServerSettings;
use gitquarry_wire::time::unix_secs;
use maud::{Html, html};
use std::sync::Arc;
use tracing::warn;

const BACKUP_URL: &str = "/_settings/backup";

/// The fields as typed, which is also what the form is drawn from: a refused
/// submit shows them again instead of what is stored.
#[derive(Clone, PartialEq, serde::Deserialize)]
pub(crate) struct BackupForm {
    #[serde(default)]
    backup_dest: String,
    // Unchecked checkboxes aren't submitted at all, so every toggle here is
    // an `Option`: `Some` means checked, `None` means the box was cleared.
    #[serde(default)]
    enabled: Option<String>,
    #[serde(default)]
    interval: String,
    #[serde(default)]
    snapshot: Option<String>,
    #[serde(default)]
    snapshot_blobs: Option<String>,
    #[serde(default)]
    class_git: Option<String>,
    #[serde(default)]
    class_lfs: Option<String>,
    #[serde(default)]
    class_releases: Option<String>,
    #[serde(default)]
    class_avatars: Option<String>,
    #[serde(default)]
    class_entities: Option<String>,
    #[serde(default)]
    class_audit: Option<String>,
    #[serde(default)]
    class_derived: Option<String>,
    #[serde(default)]
    keep: String,
    #[serde(default)]
    audit_keep_months: String,
    #[serde(default)]
    delete_grace_days: String,
    #[serde(default)]
    concurrency: String,
    #[serde(default)]
    csrf: String,
    /// What [`reauth::confirm_access_change`] checks. Never drawn back.
    #[serde(default)]
    reauth: String,
}

#[derive(serde::Deserialize)]
pub(crate) struct BackupRunForm {
    #[serde(default)]
    csrf: String,
    /// As in [`BackupForm`].
    #[serde(default)]
    reauth: String,
}

impl BackupForm {
    fn stored(settings: &ServerSettings) -> Self {
        let selection = Selection::from_settings(settings);
        let tick = |on: bool| on.then(|| "1".to_string());
        BackupForm {
            backup_dest: field(&settings.backup_dest).to_string(),
            enabled: tick(settings.backup_enabled),
            interval: field(&settings.backup_interval).to_string(),
            snapshot: tick(settings.backup_snapshot.unwrap_or(true)),
            snapshot_blobs: tick(settings.backup_snapshot_blobs.unwrap_or(false)),
            class_git: tick(selection.git),
            class_lfs: tick(selection.lfs),
            class_releases: tick(selection.releases),
            class_avatars: tick(selection.avatars),
            class_entities: tick(selection.entities),
            class_audit: tick(selection.audit),
            class_derived: tick(selection.derived),
            keep: num_field(settings.backup_keep),
            audit_keep_months: num_field(settings.backup_audit_keep_months),
            delete_grace_days: num_field(settings.backup_delete_grace_days),
            concurrency: num_field(settings.backup_concurrency),
            csrf: String::new(),
            reauth: String::new(),
        }
    }
}

fn checked(field: &Option<String>) -> bool {
    field.is_some()
}

fn num_field(v: Option<u32>) -> String {
    v.map(|n| n.to_string()).unwrap_or_default()
}

/// Empty means "unset", which every one of these fields treats as its own
/// documented default — so a blank box is a real answer here, not a
/// validation error.
fn parse_optional_u32(
    raw: &str,
    label: fn(gitquarry_i18n::Locale) -> String,
    locale: gitquarry_i18n::Locale,
) -> Result<Option<u32>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    raw.parse::<u32>()
        .map(Some)
        .map_err(|_| gitquarry_i18n::web::settings::settings_not_a_number(locale, &label(locale)))
}

/// Byte counts in a run report span "a few JSON objects" to "a night of
/// packs", so they're rendered in whichever unit keeps them readable.
fn bytes_human(n: u64) -> String {
    const UNITS: [(u64, &str); 4] = [(1 << 30, "G"), (1 << 20, "M"), (1 << 10, "K"), (1, "B")];
    for (scale, suffix) in UNITS {
        if n >= scale {
            // One decimal below 10 of a unit, none above: "1.4G" is useful,
            // "941.7M" is noise.
            let value = n as f64 / scale as f64;
            return if value < 10.0 && scale > 1 {
                format!("{value:.1}{suffix}")
            } else {
                format!("{}{suffix}", value.round() as u64)
            };
        }
    }
    "0B".to_string()
}

fn outcome_label(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Running => "running",
        Outcome::Ok => "ok",
        Outcome::Partial => "partial",
        Outcome::Failed => "failed",
    }
}

fn trigger_label(trigger: Trigger) -> &'static str {
    match trigger {
        Trigger::Scheduled => "scheduled",
        Trigger::Manual => "manual",
        Trigger::Cli => "cli",
    }
}

fn render_backup_page(
    form: &BackupForm,
    runs: &[BackupRun],
    on_replica: bool,
    csrf: &str,
    confirm: &reauth::Control,
    message: Option<Flash>,
    locale: gitquarry_i18n::Locale,
) -> Html {
    use gitquarry_i18n::web::settings as t;
    let now = unix_secs();
    html! {
        div id="backup-body" {
            (saved_in_bucket_prose(Applies::Live, locale))
            (PreEscaped(render_flash(message, locale)))
            @if on_replica {
                div class="flash flash-warn" role="status" { (t::settings_backup_on_replica(locale)) }
            }
            (settings_section(&t::settings_backup_heading(locale), Some(&t::settings_backup_prose(locale)), html! {
                form method="post" action="/_settings/backup" data-async data-async-target="#backup-body" {
                    (PreEscaped(csrf))
                    div class="field" {
                        label for="settings-backup-dest" { (t::settings_backup_dest_label(locale)) }
                        input name="backup_dest" value=(form.backup_dest)
                            placeholder=(t::settings_backup_dest_placeholder(locale)) id="settings-backup-dest";
                        p class="muted" { (t::settings_backup_dest_hint(locale)) }
                    }
                    div class="field" {
                        label {
                            input type="checkbox" name="enabled" value="1" checked[checked(&form.enabled)];
                            " " (t::settings_backup_enabled_hint(locale))
                        }
                    }
                    div class="field" {
                        label for="settings-interval" { (t::settings_backup_interval_label(locale)) }
                        input name="interval" value=(form.interval)
                            placeholder=(t::settings_backup_interval_placeholder(locale)) id="settings-interval";
                    }
                    div class="field" {
                        label {
                            input type="checkbox" name="snapshot" value="1"
                                checked[checked(&form.snapshot)];
                            " " (t::settings_backup_snapshot_hint(locale))
                        }
                    }
                    div class="field" {
                        label {
                            input type="checkbox" name="snapshot_blobs" value="1"
                                checked[checked(&form.snapshot_blobs)];
                            " " (t::settings_backup_snapshot_blobs_hint(locale))
                        }
                    }

                    h4 { (t::settings_backup_classes_heading(locale)) }
                    @for (name, on, hint) in [
                        ("class_git", &form.class_git, t::settings_backup_class_git_hint(locale)),
                        ("class_lfs", &form.class_lfs, t::settings_backup_class_lfs_hint(locale)),
                        ("class_releases", &form.class_releases, t::settings_backup_class_releases_hint(locale)),
                        ("class_avatars", &form.class_avatars, t::settings_backup_class_avatars_hint(locale)),
                        ("class_entities", &form.class_entities, t::settings_backup_class_entities_hint(locale)),
                        ("class_audit", &form.class_audit, t::settings_backup_class_audit_hint(locale)),
                        ("class_derived", &form.class_derived, t::settings_backup_class_derived_hint(locale)),
                    ] {
                        div class="field" {
                            label {
                                input type="checkbox" name=(name) value="1" checked[checked(on)];
                                " " (hint)
                            }
                        }
                    }

                    h4 { (t::settings_backup_retention_heading(locale)) }
                    div class="field" {
                        label for="settings-keep" { (t::settings_backup_keep_label(locale)) }
                        input name="keep" value=(form.keep)
                            placeholder=(t::settings_backup_keep_placeholder(locale)) id="settings-keep";
                    }
                    div class="field" {
                        label for="settings-audit-keep-months" { (t::settings_backup_audit_keep_label(locale)) }
                        input name="audit_keep_months" value=(form.audit_keep_months)
                            placeholder=(t::settings_backup_audit_keep_placeholder(locale)) id="settings-audit-keep-months";
                    }
                    div class="field" {
                        label for="settings-delete-grace-days" { (t::settings_backup_delete_grace_label(locale)) }
                        input name="delete_grace_days" value=(form.delete_grace_days)
                            placeholder=(t::settings_backup_delete_grace_placeholder(locale)) id="settings-delete-grace-days";
                        p class="muted" { (t::settings_backup_delete_grace_hint(locale)) }
                    }
                    div class="field" {
                        label for="settings-concurrency" { (t::settings_backup_concurrency_label(locale)) }
                        input name="concurrency" value=(form.concurrency)
                            placeholder=(t::settings_backup_concurrency_placeholder(locale)) id="settings-concurrency";
                    }
                    (confirm.field("settings-backup-reauth", locale))
                    p { button type="submit" { (t::settings_save_button(locale)) } }
                }
                p class="muted" { (t::settings_backup_secrets_warning(locale)) }
                // Its own form, not a second button in the one above: "run
                // now" must never carry unsaved edits into a run.
                form method="post" action="/_settings/backup/run" {
                    (PreEscaped(csrf))
                    (confirm.field("settings-backup-run-reauth", locale))
                    p { button type="submit" { (t::settings_backup_run_now_button(locale)) } }
                }
            }))
            (settings_section(&t::settings_backup_runs_heading(locale), None, html! {
                @if runs.is_empty() {
                    p class="muted" { (t::settings_backup_runs_empty(locale)) }
                } @else {
                    table {
                        thead {
                            tr {
                                th { (t::settings_backup_col_started(locale)) }
                                th { (t::settings_backup_col_outcome(locale)) }
                                th { (t::settings_backup_col_trigger(locale)) }
                                th { (t::settings_backup_col_duration(locale)) }
                                th { (t::settings_backup_col_copied(locale)) }
                                th { (t::settings_backup_col_skipped(locale)) }
                                th { (t::settings_backup_col_failed(locale)) }
                            }
                        }
                        tbody {
                            @for run in runs {
                                @let totals = run.totals();
                                tr {
                                    td { (relative_time_ago(run.started_at, now)) }
                                    td { (outcome_label(run.outcome)) }
                                    td { (trigger_label(run.trigger)) }
                                    td {
                                        @match run.duration_secs() {
                                            Some(secs) => (format!("{secs}s")),
                                            None => "-",
                                        }
                                    }
                                    td { (format!("{} ({})", totals.copied, bytes_human(totals.bytes_copied))) }
                                    td { (totals.skipped) }
                                    td { (run.failures_total) }
                                }
                            }
                        }
                    }
                    // Everything below is per-run detail that only exists
                    // when something needs an operator's attention.
                    @for run in runs {
                        @if let Some(error) = &run.error {
                            p class="flash flash-err" { (error) }
                        }
                        @if !run.unknown_keys.is_empty() {
                            p class="muted" {
                                (t::settings_backup_unknown_warning(locale))
                                @for key in &run.unknown_keys { " " code { (key) } }
                            }
                        }
                        @if !run.broken_versions.is_empty() {
                            details {
                                summary {
                                    (t::settings_backup_broken_versions_heading(locale))
                                    " (" (run.broken_versions_total) ")"
                                }
                                ul { @for version in &run.broken_versions { li { code { (version) } } } }
                            }
                        }
                        @if !run.kept.is_empty() {
                            details {
                                summary { (t::settings_backup_kept_heading(locale)) " (" (run.kept_total) ")" }
                                ul { @for kept in &run.kept { li { code { (kept) } } } }
                            }
                        }
                        @if !run.incomplete_versions.is_empty() {
                            details {
                                summary {
                                    (t::settings_backup_incomplete_versions_heading(locale))
                                    " (" (run.incomplete_versions_total) ")"
                                }
                                ul { @for version in &run.incomplete_versions { li { code { (version) } } } }
                            }
                        }
                        @if !run.failures.is_empty() {
                            details {
                                summary { (t::settings_backup_failures_heading(locale)) " (" (run.failures_total) ")" }
                                ul { @for failure in &run.failures { li { code { (failure) } } } }
                            }
                        }
                    }
                }
            }))
        }
    }
}

pub(crate) async fn handler_settings_backup_get(State(ctx): State_, headers: HeaderMap) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, BACKUP_URL).await {
        return Ok(resp);
    }
    let (settings, _etag) = storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    let on_replica = replica_mark::is_replica_cached(ctx.backend().as_ref()).await?;
    let runs = report::list_recent(ctx.backend().as_ref(), &ctx.cipher, report::LIST_LIMIT).await?;
    let locale = effective_locale(&ctx, &headers).await;
    let content = render_backup_page(
        &BackupForm::stored(&settings),
        &runs,
        on_replica,
        &csrf_field(&headers),
        &reauth::Control::for_access_change(&ctx, &headers, BACKUP_URL).await,
        None,
        locale,
    );
    Ok(render_page(&ctx, &headers, "backup", content, locale).await)
}

pub(crate) async fn handler_settings_backup_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<BackupForm>,
) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, BACKUP_URL).await {
        return Ok(resp);
    }
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let (current, etag) = storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    let on_replica = replica_mark::is_replica_cached(ctx.backend().as_ref()).await?;

    let changed = build_backup_settings(&ctx, form.clone(), current.clone(), locale);
    // Saved over this same read, so what changes after it isn't put back
    // unasked. Compared as the form shows them: the first save also writes down
    // the defaults, which changes nothing.
    let confirmed = match changed {
        Ok(changed) if BackupForm::stored(&changed) != BackupForm::stored(&current) => {
            reauth::confirm_access_change(&ctx, &headers, &form.reauth, locale)
                .await
                .map(|confirmed| (changed, confirmed))
        }
        Ok(changed) => Ok((changed, reauth::Confirmed::default())),
        Err(refused) => Err(refused),
    };
    let (settings, saved) = match confirmed {
        Ok((settings, confirmed)) => {
            save(
                &ctx,
                &headers,
                "backup",
                (&current, etag.as_deref()),
                Ok(settings),
                confirmed,
                locale,
            )
            .await?
        }
        Err(refused) => (current, Err(refused)),
    };
    let confirm = reauth::Control::for_access_change(&ctx, &headers, BACKUP_URL).await;
    let notice = gitquarry_i18n::shared::saved_to_bucket(locale);
    let runs = report::list_recent(ctx.backend().as_ref(), &ctx.cipher, report::LIST_LIMIT).await?;
    let (shown, flash) = match &saved {
        Ok(()) => (BackupForm::stored(&settings), Flash::Ok(&notice)),
        Err(refused) => (form, Flash::Err(refused)),
    };
    let content = render_backup_page(
        &shown,
        &runs,
        on_replica,
        &csrf_field(&headers),
        &confirm,
        Some(flash),
        locale,
    );
    if is_async(&headers) {
        return Ok(axum::response::Html(content.into_string()).into_response());
    }
    Ok(render_page(&ctx, &headers, "backup", content, locale).await)
}

/// Turns a submitted form into the settings to store, or into the one
/// message to show instead. `Err(String)` rather than `anyhow`: every one of
/// these is something an admin typed and can fix in the field it came from.
fn build_backup_settings(
    ctx: &AppContext,
    form: BackupForm,
    current: ServerSettings,
    locale: gitquarry_i18n::Locale,
) -> Result<ServerSettings, String> {
    use gitquarry_i18n::web::settings as t;
    let change = server_settings::Backup {
        dest: non_empty(form.backup_dest),
        enabled: checked(&form.enabled),
        interval: non_empty(form.interval),
        snapshot: checked(&form.snapshot),
        snapshot_blobs: checked(&form.snapshot_blobs),
        classes: Selection {
            git: checked(&form.class_git),
            lfs: checked(&form.class_lfs),
            releases: checked(&form.class_releases),
            avatars: checked(&form.class_avatars),
            entities: checked(&form.class_entities),
            audit: checked(&form.class_audit),
            derived: checked(&form.class_derived),
        },
        keep: parse_optional_u32(&form.keep, t::settings_backup_keep_label, locale)?,
        audit_keep_months: parse_optional_u32(&form.audit_keep_months, t::settings_backup_audit_keep_label, locale)?,
        delete_grace_days: parse_optional_u32(&form.delete_grace_days, t::settings_backup_delete_grace_label, locale)?,
        concurrency: parse_optional_u32(&form.concurrency, t::settings_backup_concurrency_label, locale)?,
    };
    change
        .apply(current, &ctx.config_path, &ctx.bucket)
        .map_err(|refused| refused.error.text(locale))
}

/// Starts a run, once whoever asks confirms who they are, and returns immediately. A backup walks the whole bucket and
/// can take hours — tying it to the lifetime of an HTTP request would mean a
/// proxy timeout kills it half-done. The run records itself in the bucket
/// (`Outcome::Running` from the start), so reloading the page is how an
/// admin watches it.
pub(crate) async fn handler_settings_backup_run_post(
    State(ctx): State_,
    headers: HeaderMap,
    Form(form): Form<BackupRunForm>,
) -> Result<Response, AppError> {
    if let Some(resp) = require_admin(&ctx, &headers, BACKUP_URL).await {
        return Ok(resp);
    }
    require_csrf(&headers, &form.csrf)?;
    let locale = effective_locale(&ctx, &headers).await;
    let confirmed = reauth::confirm_access_change(&ctx, &headers, &form.reauth, locale)
        .await
        .map(drop);
    if confirmed.is_ok() {
        let detached = Arc::clone(&ctx);
        tokio::spawn(async move {
            match schedule::run_once(&detached, Trigger::Manual, gitquarry_mirror_external::kept_objects).await {
                Ok(run) if run.outcome == Outcome::Failed => warn!(
                    reason = run.error.as_deref().unwrap_or("no reason recorded"),
                    "manual backup failed"
                ),
                Ok(_) => {}
                Err(e) => warn!(error = %e, "manual backup couldn't be recorded"),
            }
        });
    }

    let (settings, _etag) = storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher).await?;
    let on_replica = replica_mark::is_replica_cached(ctx.backend().as_ref()).await?;
    let runs = report::list_recent(ctx.backend().as_ref(), &ctx.cipher, report::LIST_LIMIT).await?;
    let started = gitquarry_i18n::web::settings::settings_backup_run_started(locale);
    let content = render_backup_page(
        &BackupForm::stored(&settings),
        &runs,
        on_replica,
        &csrf_field(&headers),
        &reauth::Control::for_access_change(&ctx, &headers, BACKUP_URL).await,
        Some(
            confirmed
                .as_ref()
                .map_or_else(|e| Flash::Err(e), |()| Flash::Ok(&started)),
        ),
        locale,
    );
    Ok(render_page(&ctx, &headers, "backup", content, locale).await)
}
