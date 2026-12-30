//! External mirrors — push/pull sync against a non-gitquarry forge
//! (GitHub/GitLab/Codeberg), see `docs/external-mirror-concept.md`. Last
//! phase of Track A: everything below is a thin transport layer over
//! `mirror::external::domain`/`access` — no sync logic lives here. Track
//! B's own last phase (MR-sync status) lives here too: a `sync_merge_requests`
//! checkbox on the mirror form, and — for a mirror with it on — a small
//! table of its `ExternalPrLink`s.

use super::mirror_deletions::{render_deletions, render_ref_status};
use super::{FlashOutcome, FormChrome, RepoConfForm};
use crate::auth::web::reauth;
use crate::webui::PreEscaped;
use crate::webui::{AppError, non_empty, repo_link, settings_section};
use anyhow::Result;
use axum::http::HeaderMap;
use gitquarry_core::app::AppContext;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::unwritten::Unwritten;
use gitquarry_mirror_external::access::{
    self, ConflictPolicy, ExternalMirror, ExternalMirrorProvider, ExternalPrLink, OnDiverge, RefDeletionMode,
    RefSyncStatus, SyncDirection, SyncPriority,
};
use gitquarry_mirror_external::deletion::PendingDeletion;
use gitquarry_mirror_external::domain::{
    self, DeleteConfirmation, DeletedIncompletely, MirrorRecords, RestorableRecords,
};
use gitquarry_mirror_external::force::ForcedOverwrite;
use gitquarry_mirror_external::release_link::ExternalReleaseLink;
use maud::{Html, html};
use std::collections::{BTreeSet, HashMap};

/// Every linked MR for every mirror in `mirrors` that has `sync_merge_requests`
/// on, keyed by mirror id — fetched once per page render/action and passed
/// down to [`render_mirrors_section`], rather than each mirror row fetching
/// its own (this can run inside a hot request path, same reasoning as
/// `access::list_external_mirrors`' own "small, curated, fine to just list"
/// tradeoff, extended one level to its MR links).
pub(crate) async fn fetch_mr_links_by_mirror(
    ctx: &AppContext,
    uid: &Uid,
    mirrors: &[(ExternalMirror, String)],
) -> Result<HashMap<String, Vec<ExternalPrLink>>> {
    let mut by_mirror = HashMap::new();
    for (mirror, _etag) in mirrors {
        if !mirror.sync_merge_requests {
            continue;
        }
        let links = access::list_mr_links(ctx.backend().as_ref(), &ctx.cipher, uid, &mirror.remote_key()).await?;
        by_mirror.insert(mirror.id.clone(), links);
    }
    Ok(by_mirror)
}

fn provider_label(p: ExternalMirrorProvider) -> &'static str {
    match p {
        ExternalMirrorProvider::GitHub => "GitHub",
        ExternalMirrorProvider::GitLab => "GitLab",
        ExternalMirrorProvider::Codeberg => "Gitea/Forgejo (Codeberg)",
        ExternalMirrorProvider::Other => "other",
    }
}

/// Reads the fields of the add and edit forms that take any value into
/// `mirror`, all but its token. One the select doesn't offer falls back to the
/// default, which overwrites and deletes nothing.
fn apply_plain_fields(mirror: &mut ExternalMirror, form: &RepoConfForm) {
    mirror.remote_url = form.remote_url.trim().to_string();
    mirror.provider = form.provider.parse().unwrap_or_default();
    mirror.direction = form.direction.parse().unwrap_or_default();
    mirror.enabled = form.mirror_enabled == "1";
    mirror.sync_merge_requests = form.sync_merge_requests == "1";
    mirror.sync_releases = form.sync_releases == "1";
    mirror.label = form.label.trim().to_string();
    mirror.branch_patterns = gitquarry_core::domain::repo::parse_csv_field(&form.branch_patterns);
    mirror.tag_patterns = gitquarry_core::domain::repo::parse_csv_field(&form.tag_patterns);
    mirror.deletions = form.deletions.parse().unwrap_or_default();
    mirror.move_tags = form.move_tags == "1";
    mirror.on_diverge = ConflictPolicy {
        branches: form.on_diverge_branches.parse().unwrap_or_default(),
        tags: form.on_diverge_tags.parse().unwrap_or_default(),
        releases: form.on_diverge_releases.parse().unwrap_or_default(),
        assets: form.on_diverge_assets.parse().unwrap_or_default(),
    };
}

/// Reads the number fields of the add and edit forms into `mirror`. One that
/// doesn't parse is refused rather than read as the default, so a typo never
/// widens the cap. Range checks are `access::validate_external_mirror`'s.
///
/// # Errors
///
/// The flash text for a number field that isn't one.
fn apply_numbers(
    mirror: &mut ExternalMirror,
    form: &RepoConfForm,
    locale: gitquarry_i18n::Locale,
) -> Result<(), String> {
    use gitquarry_i18n::web::repo_settings as t;
    mirror.max_deletions_per_run = match form.max_deletions_per_run.trim() {
        "" => None,
        cap => Some(cap.parse().map_err(|_| t::mirror_invalid_max_deletions(locale))?),
    };
    mirror.applied_retention_days = match form.applied_retention_days.trim() {
        "" => None,
        days => Some(days.parse().map_err(|_| t::mirror_invalid_retention_days(locale))?),
    };
    if let Some(days) = &form.release_trash_retention_days {
        mirror.release_trash_retention_days = match days.trim() {
            "" => None,
            days => Some(
                days.parse()
                    .map_err(|_| t::mirror_invalid_release_trash_retention(locale))?,
            ),
        };
    }
    mirror.sync_priority = match form.sync_priority.trim() {
        "" => SyncPriority::default(),
        priority => SyncPriority(priority.parse().map_err(|_| t::mirror_invalid_sync_priority(locale))?),
    };
    Ok(())
}

fn direction_label(d: SyncDirection, locale: gitquarry_i18n::Locale) -> String {
    use gitquarry_i18n::web::repo_settings as t;
    match d {
        SyncDirection::PushOnly => t::direction_push_only_label(locale),
        SyncDirection::PullOnly => t::direction_pull_only_label(locale),
        SyncDirection::Bidirectional => t::direction_bidirectional_label(locale),
    }
}

/// Dispatches `add_mirror`/`edit_mirror`/`sync_mirror_now` —
/// [`super::handler_repo_conf_post`]'s entry point for this tab, beside
/// [`delete_mirror`].
///
/// No response ever carries the mirror's token back: it is the user's own
/// forge credential, already theirs, so a flash only says it was saved.
///
/// Whoever does it confirms who they are: each one sends the repo's contents to
/// the remote, now or from then on.
pub(super) async fn save_mirror(
    ctx: &gitquarry_core::app::AppContext,
    headers: &HeaderMap,
    resolved: &gitquarry_core::app::ResolvedRepo,
    name: &str,
    form: &RepoConfForm,
    actor: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<FlashOutcome, AppError> {
    use gitquarry_i18n::web::repo_settings as t;
    match form.action.as_str() {
        "add_mirror" => {
            let mut mirror = ExternalMirror {
                token: gitquarry_mirror_external::publish::MirrorToken::new(form.token.trim().to_string()),
                ..Default::default()
            };
            apply_plain_fields(&mut mirror, form);
            if let Err(message) = apply_numbers(&mut mirror, form, locale) {
                return Ok(FlashOutcome::Invalid(message));
            }
            let confirmed = match reauth::confirm_access_change(ctx, headers, &form.reauth, locale).await {
                Ok(confirmed) => confirmed,
                Err(message) => return Ok(FlashOutcome::Invalid(message)),
            };
            let create = domain::create(ctx, &resolved.uid, mirror);
            let created = ctx.while_allowed(resolved.remote.write_guard(), create).await?;
            let refused = created.as_ref().is_err_and(|e| e.is::<Unwritten>());
            confirmed.give_back_if(ctx, refused).await;
            let created = match created {
                Ok(created) => created,
                Err(e) => return Ok(FlashOutcome::Invalid(e.to_string())),
            };
            gitquarry_core::storage::audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                actor,
                "mirror.add",
                name,
                non_empty(created.display_name()),
            )
            .await;
            Ok(FlashOutcome::Ok(t::mirror_added_token_saved(locale)))
        }
        "edit_mirror" => {
            // The CAS guard is `form.mirror_etag` — what the browser last
            // saw when it loaded this row — never the etag `get` just
            // fetched fresh (that would always match "current" and make
            // the CAS check a no-op, defeating the whole point: catching a
            // concurrent edit that landed between this page loading and
            // this submit).
            let Some((mut mirror, _current_etag)) = domain::get(ctx, &resolved.uid, &form.mirror_id)
                .await
                .map_err(AppError::from)?
            else {
                return Err(AppError::not_found(anyhow::anyhow!("no such mirror")));
            };
            apply_plain_fields(&mut mirror, form);
            let rotated_token = !form.token.trim().is_empty();
            if rotated_token {
                mirror.token = gitquarry_mirror_external::publish::MirrorToken::new(form.token.trim().to_string());
            }
            if let Err(message) = apply_numbers(&mut mirror, form, locale) {
                return Ok(FlashOutcome::Invalid(message));
            }
            let confirmed = match reauth::confirm_access_change(ctx, headers, &form.reauth, locale).await {
                Ok(confirmed) => confirmed,
                Err(message) => return Ok(FlashOutcome::Invalid(message)),
            };
            let update = domain::update(ctx, &resolved.uid, &mirror, &form.mirror_etag);
            let updated = ctx.while_allowed(resolved.remote.write_guard(), update).await?;
            let unwritten = match &updated {
                Ok(cas) => *cas == Cas::Conflict,
                Err(e) => e.is::<Unwritten>() || e.is::<domain::HostChangedTokenRequired>(),
            };
            confirmed.give_back_if(ctx, unwritten).await;
            let cas = match updated {
                Ok(cas) => cas,
                Err(e) if e.downcast_ref::<domain::HostChangedTokenRequired>().is_some() => {
                    return Ok(FlashOutcome::Invalid(
                        gitquarry_i18n::shared::settings::mirror_host_changed_token_required(locale),
                    ));
                }
                Err(e) => return Ok(FlashOutcome::Invalid(e.to_string())),
            };
            Ok(match cas {
                Cas::Ok => {
                    gitquarry_core::storage::audit::record(
                        ctx.backend().as_ref(),
                        &ctx.cipher,
                        actor,
                        "mirror.edit",
                        name,
                        non_empty(mirror.display_name()),
                    )
                    .await;
                    FlashOutcome::Ok(if rotated_token {
                        t::mirror_updated_token_saved(locale)
                    } else {
                        t::mirror_updated(locale)
                    })
                }
                Cas::Conflict => FlashOutcome::Conflict,
            })
        }
        _ => {
            // "sync_mirror_now" — the only other action this dispatcher is
            // ever called with, see `handler_repo_conf_post`'s match arm.
            // Runs inline: a mirror count per repo is small and
            // operator-curated (see `access::list_external_mirrors`'s own
            // doc comment), so one request blocking for the round trip is
            // an accepted tradeoff for an explicit "do it now" click, same
            // as `domain::repo::fork` blocking its own request.
            //
            // Targets exactly the clicked mirror via `sync_one_mirror_now`,
            // never `sync_repo_mirrors` (every mirror on the repo, and —
            // the actual bug this replaced — always reports back
            // `Ok(())` regardless of what happened, since that function's
            // whole job is the periodic tick's "never abort, just log to
            // stderr" resilience; a click needs the opposite: whatever
            // really went wrong, surfaced in the flash, not silently
            // swallowed into a log line nobody watching the browser can see).
            let Some((mirror, _etag)) = domain::get(ctx, &resolved.uid, &form.mirror_id)
                .await
                .map_err(AppError::from)?
            else {
                return Err(AppError::not_found(anyhow::anyhow!("no such mirror")));
            };
            gitquarry_core::domain::release::require_unarchived(resolved, locale).await?;
            // The code stays spent however it ends: a run that fails may have
            // written to the remote already.
            if let Err(message) = reauth::confirm_access_change(ctx, headers, &form.reauth, locale).await {
                return Ok(FlashOutcome::Invalid(message));
            }
            if let Err(e) = gitquarry_mirror_external::engine::sync_one_mirror_now(ctx, resolved, &mirror).await {
                let error = e.to_string();
                // Only when what is stored is this run's: a sync can fail
                // before it records anything.
                let held = domain::get(ctx, &resolved.uid, &mirror.id)
                    .await
                    .map_err(AppError::from)?
                    .filter(|(stored, _)| stored.last_error.as_deref() == Some(error.as_str()))
                    .and_then(|(stored, _)| stored.last_notice)
                    .and_then(|notice| super::mirror_notice::text(&notice, locale));
                return Ok(FlashOutcome::Invalid(held.unwrap_or(error)));
            }
            // Recorded like every other mirror action on this tab: this one
            // pushes the repo's refs to a third party on demand, which is
            // exactly the kind of thing an audit log exists for.
            gitquarry_core::storage::audit::record(
                ctx.backend().as_ref(),
                &ctx.cipher,
                actor,
                "mirror.sync",
                name,
                non_empty(mirror.display_name()),
            )
            .await;
            Ok(FlashOutcome::Ok(t::mirror_sync_triggered(locale)))
        }
    }
}

/// A mirror whose deletion was refused because it still has restorable
/// records, shown in the response to that click so the user can confirm.
/// Never stored.
pub(crate) struct ShownMirrorDelete {
    mirror_id: String,
    mirror_label: String,
    records: MirrorRecords,
}

/// `delete_mirror`. Without `confirm_purge` a mirror whose records can still
/// restore a ref is refused and comes back as a [`ShownMirrorDelete`]; the
/// confirmation form that panel renders sends it. Audited with how many
/// records went with the mirror.
pub(super) async fn delete_mirror(
    ctx: &AppContext,
    resolved: &gitquarry_core::app::ResolvedRepo,
    name: &str,
    form: &RepoConfForm,
    actor: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<(FlashOutcome, Option<ShownMirrorDelete>), AppError> {
    use gitquarry_i18n::web::repo_settings as t;
    // Same 404 the edit and sync paths give for an unknown id: a plain `Ok`
    // here reported "mirror removed." for a mirror that was never there (a
    // double-submitted delete, a stale page).
    let mirror = domain::get(ctx, &resolved.uid, &form.mirror_id)
        .await
        .map_err(AppError::from)?
        .map(|(mirror, _etag)| mirror);
    if mirror.is_none()
        && !domain::unfinished_deletions(ctx, &resolved.uid)
            .await
            .map_err(AppError::from)?
            .contains(&form.mirror_id)
    {
        return Err(AppError::not_found(anyhow::anyhow!("no such mirror")));
    }
    let confirmation = if form.confirm_purge == "1" {
        DeleteConfirmation::PurgeRestorable
    } else {
        DeleteConfirmation::Unconfirmed
    };
    let mirror_id = &form.mirror_id;
    let display_name = mirror.map_or_else(|| mirror_id.clone(), |mirror| mirror.display_name());
    let audit = async |records: &MirrorRecords| {
        gitquarry_core::storage::audit::record(
            ctx.backend().as_ref(),
            &ctx.cipher,
            actor,
            "mirror.delete",
            name,
            Some(records.audit_detail(&display_name, mirror_id)),
        )
        .await;
    };
    let records = match domain::delete(ctx, &resolved.uid, mirror_id, confirmation).await {
        Ok(Some(records)) => records,
        // Deleted by someone else between the read above and the delete.
        Ok(None) => return Err(AppError::not_found(anyhow::anyhow!("no such mirror"))),
        Err(e) => {
            if let Some(DeletedIncompletely(records)) = e.downcast_ref() {
                audit(records).await;
            }
            let Some(RestorableRecords(records)) = e.downcast_ref::<RestorableRecords>() else {
                return Err(AppError::from(e));
            };
            let shown = ShownMirrorDelete {
                mirror_id: mirror_id.clone(),
                mirror_label: display_name,
                records: *records,
            };
            return Ok((
                FlashOutcome::Invalid(t::delete_mirror_needs_confirmation(locale)),
                Some(shown),
            ));
        }
    };
    audit(&records).await;
    Ok((FlashOutcome::Ok(t::mirror_removed(locale, records.total)), None))
}

/// The confirmation a refused [`delete_mirror`] asks for: what would be lost,
/// and a form that sends the same deletion again with `confirm_purge`.
fn render_delete_confirmation(
    repo_name: &str,
    shown: &ShownMirrorDelete,
    csrf: &str,
    locale: gitquarry_i18n::Locale,
) -> Html {
    use gitquarry_i18n::web::repo_settings as t;
    let records = &shown.records;
    html! {
        div class="flash flash-warn" role="alert" {
            strong { (t::delete_mirror_purge_heading(locale, &shown.mirror_label)) }
            p { (t::delete_mirror_purge_warning(locale, records.restorable_deletions, records.restorable_forces, records.pending)) }
            form method="post" action=(repo_link(repo_name, "settings", "").to_string()) class="inline-form" data-async data-async-target="#mirrors-section" {
                (PreEscaped(csrf))
                input type="hidden" name="conf_action" value="delete_mirror";
                input type="hidden" name="mirror_id" value=(shown.mirror_id);
                input type="hidden" name="confirm_purge" value="1";
                button type="submit" class="danger" { (t::delete_mirror_purge_button(locale)) }
            }
            " "
            a href=(repo_link(repo_name, "settings_mirrors", "").to_string()) { (gitquarry_i18n::shared::cancel_button(locale)) }
        }
    }
}

/// What each mirror row lists beside the mirror itself, keyed by mirror id
/// and fetched once per render.
pub(crate) struct MirrorRows<'a> {
    /// Whether the repo is archived, which hides everything that writes to
    /// either side: sync now, approving deletions, every restore and force.
    pub archived: bool,
    pub mr_links: &'a HashMap<String, Vec<ExternalPrLink>>,
    pub deletion_records: &'a HashMap<String, Vec<PendingDeletion>>,
    pub forced_records: &'a HashMap<String, Vec<ForcedOverwrite>>,
    pub release_links: &'a HashMap<String, Vec<ExternalReleaseLink>>,
}

pub(super) fn ref_status_pill(ref_name: &str, status: &RefSyncStatus, locale: gitquarry_i18n::Locale) -> Html {
    use gitquarry_i18n::web::repo_settings as t;
    let (text, title, class) = match status {
        RefSyncStatus::InSync => (t::ref_status_in_sync(locale), None, "badge ok"),
        RefSyncStatus::Diverged => (t::ref_status_diverged(locale), None, "badge warn"),
        RefSyncStatus::Error(msg) => (t::ref_status_error(locale), Some(msg.clone()), "badge danger"),
    };
    html! {
        span class=(class) title=[title] { code { (ref_name) } " " (text) }
        " "
    }
}

/// One mirror's fields, prefilled for an edit (`existing = Some(...)`) or
/// blank for the add form (`existing = None`) — same field set either way,
/// just a different `action`/hidden-id and the token placeholder switching
/// between "type one" and "leave blank to keep the current one" (`existing`
/// alone decides which, no separate `is_edit` flag needed). `retry` is this very
/// form when it was refused: it supplies what was typed, all but a credential, and
/// the etag the browser loaded, so a conflict stays one.
fn render_mirror_form(
    repo_name: &str,
    existing: Option<(&ExternalMirror, &str)>,
    retry: Option<&RepoConfForm>,
    forms: FormChrome<'_>,
) -> Html {
    use gitquarry_i18n::web::repo_settings as t;
    let FormChrome { csrf, confirm, locale } = forms;
    let action_url = repo_link(repo_name, "settings", "").to_string();
    let blank = ExternalMirror {
        enabled: true,
        ..Default::default()
    };
    let (action, etag, m) = match existing {
        Some((m, etag)) => ("edit_mirror", etag, m),
        None => ("add_mirror", "", &blank),
    };
    let etag = retry.map_or(etag, |form| form.mirror_etag.as_str());
    let typed = retry.map(|form| {
        let mut typed = m.clone();
        apply_plain_fields(&mut typed, form);
        typed.remote_url = super::typed_remote(form, &m.remote_url).to_string();
        typed
    });
    let m = typed.as_ref().unwrap_or(m);
    let number = |stored: Option<u32>, typed: fn(&RepoConfForm) -> &str| {
        retry.map_or_else(
            || stored.map(|n| n.to_string()),
            |form| Some(typed(form).to_string()).filter(|typed| !typed.is_empty()),
        )
    };
    let mirror_id = m.id.as_str();
    let (remote_url, provider, direction, label) = (m.remote_url.as_str(), m.provider, m.direction, m.label.as_str());
    let csv = |patterns: &std::collections::BTreeSet<String>| {
        patterns.iter().map(String::as_str).collect::<Vec<_>>().join(", ")
    };
    // The last field: whether the class syncs at all yet, so a level for
    // assets is never shown as if it did something.
    let on_diverge_classes = [
        (
            "on_diverge_branches",
            t::on_diverge_class_branches(locale),
            m.on_diverge.branches,
            true,
        ),
        (
            "on_diverge_tags",
            t::on_diverge_class_tags(locale),
            m.on_diverge.tags,
            true,
        ),
        (
            "on_diverge_releases",
            t::on_diverge_class_releases(locale),
            m.on_diverge.releases,
            true,
        ),
        (
            "on_diverge_assets",
            t::on_diverge_class_assets(locale),
            m.on_diverge.assets,
            false,
        ),
    ];
    let resolves_on_its_own = [m.on_diverge.branches, m.on_diverge.tags, m.on_diverge.releases]
        .iter()
        .any(|level| *level != OnDiverge::Manual);
    // One form per mirror on the page, so ids carry the mirror's.
    let id_prefix = if mirror_id.is_empty() { "new" } else { mirror_id };
    let id = |name: &str| format!("mirror-{id_prefix}-{name}");
    html! {
        form method="post" action=(&action_url) {
            (PreEscaped(csrf))
            input type="hidden" name="conf_action" value=(action);
            @if !mirror_id.is_empty() {
                input type="hidden" name="mirror_id" value=(mirror_id);
                input type="hidden" name="mirror_etag" value=(etag);
            }
            div class="field" {
                label for=(id("label")) { (t::mirror_field_label_label(locale)) }
                input name="label" value=(label) placeholder=(t::mirror_label_placeholder(locale)) id=(id("label"));
            }
            div class="field" {
                label for=(id("remote_url")) { (t::mirror_field_label_url(locale)) }
                input type="url" name="remote_url" value=(remote_url) required size="40" placeholder=(t::mirror_url_placeholder(locale)) id=(id("remote_url"));
            }
            div class="field" {
                label for=(id("token")) { (t::mirror_field_label_token(locale)) }
                input type="password" name="token" size="24"
                    placeholder=(if mirror_id.is_empty() { t::mirror_token_placeholder_new(locale) } else { t::mirror_token_placeholder_unchanged(locale) }) id=(id("token"));
                @if !mirror_id.is_empty() {
                    span class="hint" { (gitquarry_i18n::shared::settings::mirror_token_host_change_hint(locale)) }
                }
            }
            div class="field" {
                label for=(id("provider")) { (t::mirror_field_label_provider(locale)) }
                select name="provider" id=(id("provider")) {
                    option value="github" selected[provider == ExternalMirrorProvider::GitHub] { "GitHub" }
                    option value="gitlab" selected[provider == ExternalMirrorProvider::GitLab] { "GitLab" }
                    option value="codeberg" selected[provider == ExternalMirrorProvider::Codeberg] { (provider_label(ExternalMirrorProvider::Codeberg)) }
                    option value="other" selected[provider == ExternalMirrorProvider::Other] { "other" }
                }
            }
            div class="field" {
                label for=(id("direction")) { (t::mirror_field_label_direction(locale)) }
                select name="direction" id=(id("direction")) {
                    option value="bidirectional" selected[direction == SyncDirection::Bidirectional] { (t::direction_bidirectional_option(locale)) }
                    option value="push_only" selected[direction == SyncDirection::PushOnly] { (t::direction_push_only_option(locale)) }
                    option value="pull_only" selected[direction == SyncDirection::PullOnly] { (t::direction_pull_only_option(locale)) }
                }
            }
            (super::checkbox("mirror_enabled", m.enabled, &t::mirror_field_label_enabled(locale)))
            (super::checkbox("sync_merge_requests", m.sync_merge_requests, &t::mirror_field_label_sync_merge_requests(locale)))
            (super::release_status::render_sync_releases_field(m, provider != ExternalMirrorProvider::Other, locale))
            div class="field" {
                label for=(id("branch_patterns")) { (t::mirror_field_label_branch_patterns(locale)) }
                input name="branch_patterns" value=(csv(&m.branch_patterns)) size="40"
                    placeholder=(t::mirror_branch_patterns_placeholder(locale)) id=(id("branch_patterns"));
            }
            div class="field" {
                label for=(id("tag_patterns")) { (t::mirror_field_label_tag_patterns(locale)) }
                input name="tag_patterns" value=(csv(&m.tag_patterns)) size="40"
                    placeholder=(t::mirror_tag_patterns_placeholder(locale)) id=(id("tag_patterns"));
            }
            (super::checkbox("move_tags", m.move_tags, &t::mirror_field_label_move_tags(locale)))
            div class="field" {
                label for=(id("deletions")) { (t::mirror_field_label_deletions(locale)) }
                select name="deletions" id=(id("deletions")) {
                    option value="off" selected[m.deletions == RefDeletionMode::Off] { (t::deletions_off_option(locale)) }
                    option value="confirm" selected[m.deletions == RefDeletionMode::Confirm] { (t::deletions_confirm_option(locale)) }
                    option value="auto" selected[m.deletions == RefDeletionMode::Auto] { (t::deletions_auto_option(locale)) }
                }
            }
            div class="field" {
                label for=(id("max_deletions_per_run")) { (t::mirror_field_label_max_deletions(locale)) }
                input type="number" name="max_deletions_per_run" min="1" max=(access::MAX_DELETIONS_PER_RUN)
                    value=[number(m.max_deletions_per_run, |f| &f.max_deletions_per_run)] placeholder=(t::mirror_max_deletions_placeholder(locale)) id=(id("max_deletions_per_run"));
            }
            div class="field" {
                label for=(id("applied_retention_days")) { (t::mirror_field_label_retention_days(locale)) }
                input type="number" name="applied_retention_days" min="1" max=(access::MAX_APPLIED_RETENTION_DAYS)
                    value=[number(m.applied_retention_days, |f| &f.applied_retention_days)] placeholder=(t::mirror_retention_days_placeholder(locale)) id=(id("applied_retention_days"));
            }
            div class="field" {
                label for=(id("release_trash_retention_days")) { (t::mirror_field_label_release_trash_retention(locale)) }
                input type="number" name="release_trash_retention_days" min="0" max=(access::MAX_RELEASE_TRASH_RETENTION_DAYS)
                    value=[number(m.release_trash_retention_days, |f| f.release_trash_retention_days.as_deref().unwrap_or(""))] placeholder=(t::mirror_retention_days_placeholder(locale)) id=(id("release_trash_retention_days"));
            }
            p class="hint" { (t::mirror_deletions_hint(locale)) }
            // Always there, so choosing "automatic" in the select is read
            // against it before the save; it turns into an alert once stored.
            p class=(if m.deletions == RefDeletionMode::Auto { "flash flash-warn" } else { "hint" }) role=[(m.deletions == RefDeletionMode::Auto).then_some("alert")] {
                (t::deletions_auto_warning(locale))
            }
            fieldset {
                legend { (t::mirror_on_diverge_heading(locale)) }
                @for (name, class_label, level, syncs) in &on_diverge_classes {
                    div class="field" {
                        label for=(id(name)) { (class_label) }
                        select name=(name) id=(id(name)) {
                            option value="manual" selected[*level == OnDiverge::Manual] { (t::on_diverge_manual_option(locale)) }
                            option value="local_wins" selected[*level == OnDiverge::LocalWins] { (t::on_diverge_local_wins_option(locale)) }
                            option value="remote_wins" selected[*level == OnDiverge::RemoteWins] { (t::on_diverge_remote_wins_option(locale)) }
                            option value="newest_wins" selected[*level == OnDiverge::NewestWins] { (t::on_diverge_newest_wins_option(locale)) }
                        }
                        @if !syncs {
                            span class="hint" { (t::on_diverge_no_effect_yet(locale)) }
                        }
                    }
                }
                p class="hint" { (t::mirror_on_diverge_hint(locale)) }
                p class="hint" { (t::on_diverge_releases_hint(locale)) }
                // Same shape as the automatic-deletion warning above.
                p class=(if resolves_on_its_own { "flash flash-warn" } else { "hint" }) role=[resolves_on_its_own.then_some("alert")] {
                    (t::on_diverge_auto_warning(locale))
                }
            }
            div class="field" {
                label for=(id("sync_priority")) { (t::mirror_field_label_sync_priority(locale)) }
                input type="number" name="sync_priority" min="0" max=(SyncPriority::MAX) value=[number(Some(m.sync_priority.0.into()), |f| &f.sync_priority)] id=(id("sync_priority"));
            }
            p class="hint" { (t::mirror_sync_priority_hint(locale)) }
            (confirm.field(&id("reauth"), locale))
            button type="submit" {
                (if mirror_id.is_empty() { t::add_mirror_button(locale) } else { t::save_mirror_button(locale) })
            }
        }
    }
}

/// One mirror's linked MRs — local number, external number, and the
/// last-synced cursor (`ExternalPrLink::remote_updated_cursor`), all a
/// settings-tab operator needs to sanity-check Track B's sync without
/// digging into storage directly. Nothing here is actionable (no
/// merge/close/comment buttons) — that's the merge-request pages themselves.
fn render_mr_links_table(
    links: &[ExternalPrLink],
    provider: ExternalMirrorProvider,
    locale: gitquarry_i18n::Locale,
) -> Html {
    use gitquarry_i18n::web::repo_settings as t;
    // Each forge's own way of writing the number, as its pages show it.
    let external_sigil = match provider {
        ExternalMirrorProvider::GitLab => "!",
        ExternalMirrorProvider::GitHub | ExternalMirrorProvider::Codeberg | ExternalMirrorProvider::Other => "#",
    };
    html! {
        @if links.is_empty() {
            p class="muted" { em { (t::no_linked_mrs_hint(locale)) } }
        } @else {
            div class="scroll-x" {
            table class="list" {
                tr {
                    th { (t::mr_link_table_header_local(locale)) }
                    th { (t::mr_link_table_header_external(locale)) }
                    th { (t::mr_link_table_header_cursor(locale)) }
                }
                @for link in links {
                    tr {
                        td { "!" (link.local_number) }
                        td { (external_sigil) (link.external_number) }
                        td { code { (link.remote_updated_cursor) } }
                    }
                }
            }
            }
        }
    }
}

/// `delete_confirm` is the panel of a deletion just refused, rendered inside
/// `#mirrors-section` so the async swap of that click shows it. `retry` is the
/// form that was refused, whichever it was.
pub(crate) fn render_mirrors_section(
    repo_name: &str,
    mirrors: &[(ExternalMirror, String)],
    unfinished_deletions: &BTreeSet<String>,
    rows: MirrorRows<'_>,
    delete_confirm: Option<&ShownMirrorDelete>,
    retry: Option<&RepoConfForm>,
    forms: FormChrome<'_>,
) -> Html {
    use gitquarry_i18n::web::repo_settings as t;
    let FormChrome { csrf, confirm, locale } = forms;
    let MirrorRows {
        archived,
        mr_links,
        deletion_records,
        forced_records,
        release_links,
    } = rows;
    let action_url = repo_link(repo_name, "settings", "").to_string();
    // The `id` sits on a wrapper outside the card rather than on the card
    // itself: `settings_section` takes no `id`, and the async swap replaces
    // this whole element (see `data-async-target` below).
    html! {
        div id="mirrors-section" {
        @if let Some(shown) = delete_confirm {
            (render_delete_confirmation(repo_name, shown, csrf, locale))
        }
        (settings_section(&t::mirrors_heading(locale), Some(&t::mirrors_prose(locale)), html! {
        // Without a row of their own nothing on the page could retry them.
        @for id in unfinished_deletions {
            p {
                (t::unfinished_mirror_deletion(locale, id)) " "
                form method="post" action=(&action_url) class="inline-form" data-async data-async-target="#mirrors-section" {
                    (PreEscaped(csrf))
                    input type="hidden" name="conf_action" value="delete_mirror";
                    input type="hidden" name="mirror_id" value=(id);
                    button type="submit" { (t::delete_mirror_button(locale)) }
                }
            }
        }
        @if mirrors.is_empty() {
            p { em { (t::no_mirrors_hint(locale)) } }
        } @else {
            div class="scroll-x" {
            table class="list" {
                tr {
                    th { (t::mirror_table_header_label(locale)) }
                    th { (t::mirror_table_header_provider(locale)) }
                    th { (t::mirror_table_header_direction(locale)) }
                    th { (t::mirror_table_header_status(locale)) }
                    th { (t::mirror_table_header_actions(locale)) }
                }
                @for (mirror, etag) in mirrors {
                    tr {
                        td { (mirror.display_name()) }
                        td { (provider_label(mirror.provider)) }
                        td { (direction_label(mirror.direction, locale)) }
                        td {
                            // Before the per-ref pills: a whole-mirror
                            // failure means the per-ref state below is
                            // whatever the last successful sync left, not
                            // what this mirror looks like now.
                            @if let Some(error) = &mirror.last_error {
                                @if let Some(held) = mirror.last_notice.as_ref().and_then(|n| super::mirror_notice::text(n, locale)) {
                                    span class="badge warn" title=(error) { (t::mirror_held_back(locale)) }
                                    " " span class="muted" { (held) }
                                } @else {
                                    span class="badge danger" title=(error) { (t::mirror_last_error(locale)) }
                                    // Spelled out too, not only in the tooltip: a
                                    // failure the sync can't get past on its own (a
                                    // sha256 repo against a sha1-only forge) needs
                                    // the operator to read what to fix.
                                    " " span class="muted" { (error) }
                                }
                                " "
                            }
                            @if mirror.ref_status.is_empty() && mirror.last_error.is_none() {
                                em { "—" }
                            }
                            (render_ref_status(repo_name, mirror, csrf, locale))
                        }
                        td {
                            @if !archived {
                                form method="post" action=(&action_url) class="inline-form" data-async data-async-target="#mirrors-section" {
                                    (PreEscaped(csrf))
                                    input type="hidden" name="conf_action" value="sync_mirror_now";
                                    input type="hidden" name="mirror_id" value=(mirror.id);
                                    (confirm.inline(locale))
                                    button type="submit" { (t::sync_now_button(locale)) }
                                }
                                " "
                            }
                            form method="post" action=(&action_url) class="inline-form" data-async data-async-target="#mirrors-section" data-confirm=(t::delete_mirror_confirm(locale, &mirror.display_name())) {
                                (PreEscaped(csrf))
                                input type="hidden" name="conf_action" value="delete_mirror";
                                input type="hidden" name="mirror_id" value=(mirror.id);
                                button type="submit" { (t::delete_mirror_button(locale)) }
                            }
                        }
                    }
                    @if mirror.sync_merge_requests {
                        tr {
                            td colspan="5" {
                                strong { (t::linked_mrs_heading(locale)) }
                                (render_mr_links_table(mr_links.get(&mirror.id).map_or(&[][..], Vec::as_slice), mirror.provider, locale))
                            }
                        }
                    }
                    @if mirror.sync_releases {
                        tr {
                            td colspan="5" {
                                (super::release_status::render_release_status(mirror, release_links.get(&mirror.id).map_or(&[][..], Vec::as_slice), locale))
                            }
                        }
                    }
                    tr {
                        td colspan="5" {
                            (render_deletions(repo_name, mirror, deletion_records.get(&mirror.id).map_or(&[][..], Vec::as_slice), archived, csrf, locale))
                            (super::mirror_force::render_records(repo_name, mirror, forced_records.get(&mirror.id).map_or(&[][..], Vec::as_slice), archived, csrf, locale))
                        }
                    }
                    tr {
                        td colspan="5" {
                            (render_mirror_form(
                                repo_name,
                                Some((mirror, etag.as_str())),
                                retry.filter(|f| f.action == "edit_mirror" && f.mirror_id == mirror.id),
                                forms,
                            ))
                        }
                    }
                }
            }
            }
        }
        h4 { (t::add_mirror_heading(locale)) }
        (render_mirror_form(repo_name, None, retry.filter(|f| f.action == "add_mirror"), forms))
        }))
        }
    }
}
