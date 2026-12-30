//! The deletion half of the mirrors tab: the per-ref status split into
//! branches and tags with each ref's reason, the `Confirm` queue with its
//! approve/discard buttons, and the history of applied deletions with a
//! restore button. The sync, the queue and the restore are
//! `gitquarry_mirror_external::deletion`'s; nothing here decides what is
//! deleted.
//!
//! The approve, discard and restore forms carry the side, ref and sha the
//! page showed, never "whatever is queued now": a run that re-planned a ref
//! at another sha in between makes the click refuse instead of deciding about
//! a commit nobody looked at. A queued release or asset deletion is named the
//! same way, by its tag, asset and the etag, sha256 or forge id it was judged
//! on. Those same calls audit the decision.

use super::mirrors::ref_status_pill;
use super::{FlashOutcome, RepoConfForm};
use crate::webui::PreEscaped;
use crate::webui::{AppError, repo_link};
use anyhow::Result;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::domain::release;
use gitquarry_core::storage::uid::Uid;
use gitquarry_mirror_external::access::{ExternalMirror, RefDeletionMode, RefStatusReason, RefSyncStatus};
use gitquarry_mirror_external::deletion::{
    DecisionRefused, DeletionBlock, DeletionDecision, DeletionSide, PendingDeletion, PendingRef, PendingRelease,
    PendingStatus, ReleaseDeletion, RestoreRefused, RestoreRequest, approve, approve_release, cancel, cancel_release,
    list_pending, on_former_remote, preview_deletions, restorable, restore_deleted_ref,
};
use gitquarry_mirror_external::divergence::MirrorRefName;
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::releases::{ReleaseDeletionBlock, ReleaseDeletionPreview};
use maud::{Html, html};
use std::collections::HashMap;

/// Longest ref name a form entry may carry; git's own limit is far higher
/// but nothing a mirror syncs is near this.
const MAX_REF_LEN: usize = 1024;
/// Longest asset name or precondition a release entry may carry: far over
/// any file name a forge takes, an S3 etag, a sha256 or a forge id.
const MAX_RELEASE_FIELD_LEN: usize = 512;

/// Every mirror's deletion queue and applied history, keyed by mirror id,
/// fetched once per render like `mirrors::fetch_mr_links_by_mirror`.
pub(crate) async fn fetch_deletion_records(
    ctx: &AppContext,
    uid: &Uid,
    mirrors: &[(ExternalMirror, String)],
) -> Result<HashMap<String, Vec<PendingDeletion>>> {
    let mut by_mirror = HashMap::with_capacity(mirrors.len());
    for (mirror, _etag) in mirrors {
        by_mirror.insert(mirror.id.clone(), list_pending(ctx, uid, &mirror.id).await?);
    }
    Ok(by_mirror)
}

fn side_from_str(s: &str) -> Option<DeletionSide> {
    match s {
        "local" => Some(DeletionSide::Local),
        "remote" => Some(DeletionSide::Remote),
        _ => None,
    }
}

/// A branch or tag name as the sync stores it. Narrower than git's own rules
/// on purpose: the value ends up in a bucket key lookup and, for a restore,
/// in a `git push` refspec.
fn valid_ref_name(name: &str) -> bool {
    (name.starts_with("refs/heads/") || name.starts_with("refs/tags/"))
        && name.len() <= MAX_REF_LEN
        && !name.contains("..")
        && !name.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// One approve/discard form line: `<side> <sha> <ref>` for a ref, or
/// `release <side> <precondition> <hex tag> [<hex asset>]` for a release or
/// one of its assets. Tag and asset are hex because an asset name may hold
/// spaces.
enum Entry {
    Ref {
        side: DeletionSide,
        sha: String,
        ref_name: String,
    },
    Release {
        side: DeletionSide,
        precondition: String,
        tag: String,
        asset: Option<String>,
    },
}

impl Entry {
    fn parse(line: &str) -> Option<Self> {
        let mut parts = line.split(' ');
        let first = parts.next()?;
        if first == "release" {
            return Self::parse_release(parts);
        }
        let side = side_from_str(first)?;
        let sha = parts.next()?;
        let ref_name = parts.next()?;
        if parts.next().is_some() || gitquarry_core::validate::validate_sha(sha).is_err() || !valid_ref_name(ref_name) {
            return None;
        }
        Some(Entry::Ref {
            side,
            sha: sha.to_string(),
            ref_name: ref_name.to_string(),
        })
    }

    fn parse_release(mut parts: std::str::Split<'_, char>) -> Option<Self> {
        let side = side_from_str(parts.next()?)?;
        let precondition = parts.next()?;
        let tag = from_hex(parts.next()?)?;
        let asset = parts.next().map(from_hex);
        if parts.next().is_some() || !valid_release_field(precondition) {
            return None;
        }
        let asset = match asset {
            Some(name) => Some(name.filter(|n| valid_asset_name(n))?),
            None => None,
        };
        gitquarry_mirror_external::validate::validate_mirror_ref_name(&format!("refs/tags/{tag}")).ok()?;
        Some(Entry::Release {
            side,
            precondition: precondition.to_string(),
            tag,
            asset,
        })
    }

    fn encode(record: &PendingDeletion) -> String {
        match record.release_target() {
            None => format!("{} {} {}", record.side.as_str(), record.expected_sha, record.ref_name),
            Some(target) => {
                let mut line = format!(
                    "release {} {} {}",
                    target.side.as_str(),
                    target.precondition,
                    to_hex(target.tag)
                );
                if let Some(asset) = target.asset {
                    line.push(' ');
                    line.push_str(&to_hex(asset));
                }
                line
            }
        }
    }
}

/// Not empty, within [`MAX_RELEASE_FIELD_LEN`], and free of whitespace and
/// control characters, which the line format and the audit detail rely on.
fn valid_release_field(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_RELEASE_FIELD_LEN
        && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// An asset name may hold spaces, which its hex form keeps out of the line,
/// but never a path separator or a control character.
fn valid_asset_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_RELEASE_FIELD_LEN && !name.chars().any(|c| c == '/' || c.is_control())
}

fn to_hex(text: &str) -> String {
    gitquarry_wire::hex::encode(text.as_bytes())
}

fn from_hex(hex: &str) -> Option<String> {
    if !hex.len().is_multiple_of(2) || hex.len() > MAX_RELEASE_FIELD_LEN * 2 {
        return None;
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

fn parse_entries(raw: &str) -> Option<Vec<Entry>> {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(Entry::parse)
        .collect()
}

fn decision_refused_text(refused: &DecisionRefused, locale: gitquarry_i18n::Locale) -> String {
    use gitquarry_i18n::web::repo_settings as t;
    match refused {
        DecisionRefused::NotFound => t::deletions_refused_not_found(locale),
        DecisionRefused::ShaChanged => t::deletions_refused_sha_changed(locale),
        DecisionRefused::Cancelled => t::deletions_refused_cancelled(locale),
        DecisionRefused::Archived => gitquarry_i18n::shared::repo::repo_is_archived(locale),
        DecisionRefused::ReleaseChanged => t::deletions_refused_release_changed(locale),
    }
}

fn restore_refused_text(refused: &RestoreRefused, locale: gitquarry_i18n::Locale) -> String {
    use gitquarry_i18n::web::repo_settings as t;
    match refused {
        RestoreRefused::NoRecord => t::restore_refused_no_record(locale),
        RestoreRefused::RefExists { sha } => t::restore_refused_ref_exists(locale, sha),
        RestoreRefused::OtherKind => t::restore_refused_other_kind(locale),
        RestoreRefused::Nested { other } => t::restore_refused_nested(locale, other),
        RestoreRefused::ObjectsMissing => t::restore_refused_objects_missing(locale),
        RestoreRefused::Policy(reason) => t::restore_refused_policy(locale, reason),
        RestoreRefused::Archived => gitquarry_i18n::shared::repo::repo_is_archived(locale),
        RestoreRefused::Deleted => gitquarry_i18n::shared::repo::write_lost_repo(locale),
        RestoreRefused::MirrorChanged => t::refused_mirror_changed(locale),
    }
}

/// The full ref name of what the restore form's name field holds: what is
/// typed there is a branch or tag name as people write it, `rescued`, of the
/// same kind as `deleted`, or the full name.
///
/// # Errors
///
/// Not a name a mirror syncs.
fn parse_new_name(typed: &str, deleted: &str) -> Result<MirrorRefName> {
    if typed.starts_with("refs/") {
        return typed.parse();
    }
    let kind = match deleted.starts_with("refs/tags/") {
        true => "refs/tags/",
        false => "refs/heads/",
    };
    format!("{kind}{typed}").parse()
}

/// Dispatches `approve_deletions`, `discard_deletions`, `restore_deletion`
/// and `preview_deletions`. All four are Owner-tier like the rest of the
/// tab (see `needs_owner_tier`).
pub(super) async fn save_deletions(
    ctx: &AppContext,
    resolved: &ResolvedRepo,
    name: &str,
    form: &RepoConfForm,
    actor: &str,
    locale: gitquarry_i18n::Locale,
) -> Result<FlashOutcome, AppError> {
    use gitquarry_i18n::web::repo_settings as t;
    let Some((mirror, _etag)) = domain::get(ctx, &resolved.uid, &form.mirror_id)
        .await
        .map_err(AppError::from)?
    else {
        return Err(AppError::not_found(anyhow::anyhow!("no such mirror")));
    };
    match form.action.as_str() {
        action @ ("approve_deletions" | "discard_deletions") => {
            let Some(entries) = parse_entries(&form.deletion_entries) else {
                return Ok(FlashOutcome::Invalid(t::deletions_invalid_entry(locale)));
            };
            if entries.is_empty() {
                return Ok(FlashOutcome::Invalid(t::deletions_nothing_selected(locale)));
            }
            let approving = action == "approve_deletions";
            if approving {
                release::require_unarchived(resolved, locale).await?;
            }
            for entry in &entries {
                let (uid, id) = (&resolved.uid, &mirror.id);
                let decided = match entry {
                    Entry::Ref { side, sha, ref_name } => {
                        let target = PendingRef {
                            side: *side,
                            ref_name,
                            expected_sha: sha,
                        };
                        match approving {
                            true => approve(ctx, uid, name, id, target, actor).await,
                            false => cancel(ctx, uid, name, id, target, actor).await,
                        }
                    }
                    Entry::Release {
                        side,
                        precondition,
                        tag,
                        asset,
                    } => {
                        let target = PendingRelease {
                            side: *side,
                            tag,
                            asset: asset.as_deref(),
                            precondition,
                        };
                        match approving {
                            true => approve_release(ctx, uid, name, id, target, actor).await,
                            false => cancel_release(ctx, uid, name, id, target, actor).await,
                        }
                    }
                };
                match decided {
                    Ok(()) => {}
                    Err(e) => match e.downcast_ref::<DecisionRefused>() {
                        Some(refused) => return Ok(FlashOutcome::Invalid(decision_refused_text(refused, locale))),
                        None => return Err(AppError::from(e)),
                    },
                }
            }
            Ok(FlashOutcome::Ok(if approving {
                t::deletions_approved_flash(locale, entries.len())
            } else {
                t::deletions_discarded_flash(locale, entries.len())
            }))
        }
        "restore_deletion" => {
            let (Some(side), true, true) = (
                side_from_str(&form.restore_side),
                valid_ref_name(&form.restore_ref),
                gitquarry_core::validate::validate_sha(&form.restore_sha).is_ok(),
            ) else {
                return Ok(FlashOutcome::Invalid(t::deletions_invalid_restore(locale)));
            };
            release::require_unarchived(resolved, locale).await?;
            let new_name = match form.restore_as.trim() {
                "" => None,
                typed => {
                    let Ok(name) = parse_new_name(typed, &form.restore_ref) else {
                        return Ok(FlashOutcome::Invalid(t::deletions_invalid_new_name(locale)));
                    };
                    Some(name)
                }
            };
            let request = RestoreRequest {
                side,
                ref_name: &form.restore_ref,
                expected_sha: Some(&form.restore_sha),
                new_name: new_name.as_ref(),
            };
            match restore_deleted_ref(ctx, resolved, &mirror, request, actor).await {
                Ok(plan) if plan.already_there => Ok(FlashOutcome::Ok(t::deletions_restored_already_flash(
                    locale,
                    &plan.ref_name,
                ))),
                Ok(plan) => Ok(FlashOutcome::Ok(t::deletions_restored_flash(locale, &plan.ref_name))),
                Err(e) => match e.downcast_ref::<RestoreRefused>() {
                    Some(refused) => Ok(FlashOutcome::Invalid(restore_refused_text(refused, locale))),
                    // Already redacted of the mirror's token by the restore.
                    None => Ok(FlashOutcome::Invalid(e.to_string())),
                },
            }
        }
        // "preview_deletions": the sync's own planner against both sides as
        // they are now, which costs one `ls-remote` and, for a mirror that
        // syncs releases, their list on the forge, so only on a click.
        _ => {
            let preview = match preview_deletions(ctx, &resolved.uid, &mirror.id).await {
                Ok(preview) => preview,
                Err(e) => return Ok(FlashOutcome::Invalid(e.to_string())),
            };
            let refs = preview
                .plan
                .candidates
                .iter()
                .map(|c| c.ref_name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let mut texts = release_preview_text(&preview.releases, locale);
            let refs_text = match preview.plan.decision {
                _ if preview.archived => Some(t::deletions_preview_archived(locale)),
                DeletionDecision::Nothing if !texts.is_empty() => None,
                DeletionDecision::Nothing => Some(t::deletions_preview_nothing(locale)),
                _ if preview.first_run => Some(t::deletions_preview_first_run(locale, &refs)),
                DeletionDecision::Queue => Some(t::deletions_preview_queue(locale, &refs)),
                DeletionDecision::Apply => Some(t::deletions_preview_apply(locale, &refs)),
                DeletionDecision::Blocked(DeletionBlock::Capped { cap }) => {
                    Some(t::deletions_preview_capped(locale, cap, &refs))
                }
                DeletionDecision::Blocked(DeletionBlock::RemoteEmpty) => {
                    Some(t::deletions_preview_remote_empty(locale, &refs))
                }
            };
            texts.splice(0..0, refs_text);
            Ok(FlashOutcome::Ok(texts.join("; ")))
        }
    }
}

fn reason_text(reason: RefStatusReason, locale: gitquarry_i18n::Locale) -> String {
    use gitquarry_i18n::web::repo_settings as t;
    match reason {
        RefStatusReason::TagMoved => t::ref_reason_tag_moved(locale),
        RefStatusReason::Protected => t::ref_reason_protected(locale),
        RefStatusReason::NotACommit => t::ref_reason_not_a_commit(locale),
        RefStatusReason::DeletedOneSide => t::ref_reason_deleted_one_side(locale),
        RefStatusReason::DeleteConflict => t::ref_reason_delete_conflict(locale),
        RefStatusReason::DeletionPending => t::ref_reason_deletion_pending(locale),
        RefStatusReason::DeletionCapped => t::ref_reason_deletion_capped(locale),
        RefStatusReason::RemoteEmpty => t::ref_reason_remote_empty(locale),
        RefStatusReason::Unknown => t::ref_reason_unknown(locale),
    }
}

/// Whether a ref's two sides both exist and differ, so that a difference can
/// be shown: a deletion leaves one side without the ref.
fn has_two_sides(reason: Option<RefStatusReason>) -> bool {
    match reason {
        None
        | Some(
            RefStatusReason::TagMoved
            | RefStatusReason::Protected
            | RefStatusReason::NotACommit
            | RefStatusReason::Unknown,
        ) => true,
        Some(
            RefStatusReason::DeletedOneSide
            | RefStatusReason::DeleteConflict
            | RefStatusReason::DeletionPending
            | RefStatusReason::DeletionCapped
            | RefStatusReason::RemoteEmpty,
        ) => false,
    }
}

/// The per-ref status of one mirror, branches and tags apart, each pill
/// followed by the reason the sync recorded for it, and a diverged ref by the
/// button that shows its difference.
pub(super) fn render_ref_status(
    repo_name: &str,
    mirror: &ExternalMirror,
    csrf: &str,
    locale: gitquarry_i18n::Locale,
) -> Html {
    use gitquarry_i18n::web::repo_settings as t;
    let (tags, branches): (Vec<_>, Vec<_>) = mirror
        .ref_status
        .iter()
        .partition(|(name, _)| name.starts_with("refs/tags/"));
    let group = |heading: String, refs: &[(&String, &RefSyncStatus)]| {
        html! {
            @if !refs.is_empty() {
                div class="ref-status-group" {
                    strong { (heading) } ": "
                    @for (ref_name, status) in refs {
                        (ref_status_pill(ref_name, status, locale))
                        @let reason = mirror.ref_status_reasons.get(*ref_name).copied();
                        @if let Some(reason) = reason {
                            span class="muted" { "(" (reason_text(reason, locale)) ") " }
                        }
                        @if **status == RefSyncStatus::Diverged && has_two_sides(reason) {
                            (super::mirror_diff::view_button(repo_name, &mirror.id, ref_name, csrf, locale))
                        }
                    }
                }
            }
        }
    };
    html! {
        (group(t::mirror_branches_heading(locale), &branches))
        (group(t::mirror_tags_heading(locale), &tags))
    }
}

fn status_text(status: PendingStatus, locale: gitquarry_i18n::Locale) -> String {
    use gitquarry_i18n::web::repo_settings as t;
    match status {
        PendingStatus::Pending => t::deletions_status_pending(locale),
        PendingStatus::Approved => t::deletions_status_approved(locale),
        PendingStatus::Cancelled => t::deletions_status_cancelled(locale),
        PendingStatus::Applied | PendingStatus::Restored => String::new(),
    }
}

fn side_text(side: DeletionSide, locale: gitquarry_i18n::Locale) -> String {
    use gitquarry_i18n::web::repo_settings as t;
    match side {
        DeletionSide::Local => t::deletions_side_local(locale),
        DeletionSide::Remote => t::deletions_side_remote(locale),
    }
}

fn release_text(tag: &str, asset: Option<&str>, locale: gitquarry_i18n::Locale) -> String {
    use gitquarry_i18n::web::repo_settings as t;
    match asset {
        None => t::deletions_release_label(locale, tag),
        Some(asset) => t::deletions_asset_label(locale, tag, asset),
    }
}

/// What the previewed run would do with releases, one sentence per outcome.
fn release_preview_text(preview: &ReleaseDeletionPreview, locale: gitquarry_i18n::Locale) -> Vec<String> {
    use gitquarry_i18n::web::repo_settings as t;
    let list = |entries: &[ReleaseDeletion]| {
        let named = entries.iter().map(|e| {
            let what = release_text(&e.tag, e.asset.as_deref(), locale);
            t::deletions_preview_on_side(locale, &what, &side_text(e.side, locale))
        });
        named.collect::<Vec<_>>().join(", ")
    };
    let Some(block) = preview.blocked else {
        let mut texts = Vec::new();
        if !preview.delete.is_empty() {
            texts.push(t::deletions_preview_releases_apply(locale, &list(&preview.delete)));
        }
        if !preview.queue.is_empty() {
            texts.push(t::deletions_preview_releases_queue(locale, &list(&preview.queue)));
        }
        return texts;
    };
    let held = [preview.delete.as_slice(), preview.queue.as_slice()].concat();
    let held = list(&held);
    vec![match block {
        ReleaseDeletionBlock::FirstRun => t::deletions_preview_releases_first_run(locale, &held),
        ReleaseDeletionBlock::MassVanish { vanished, linked } => {
            t::deletions_preview_releases_vanished(locale, vanished, linked, &held)
        }
        ReleaseDeletionBlock::Capped { left } => t::deletions_preview_releases_capped(locale, left, &held),
    }]
}

/// An etag or a sha256 cut like a commit sha; a forge id is shown whole.
fn short_precondition(precondition: &str) -> &str {
    let trimmed = precondition.trim_matches('"');
    trimmed.get(..12).unwrap_or(trimmed)
}

fn decision_form(
    action_url: &str,
    csrf: &str,
    mirror_id: &str,
    action: &str,
    label: String,
    entries: &[&PendingDeletion],
) -> Html {
    let encoded = entries.iter().map(|r| Entry::encode(r)).collect::<Vec<_>>().join("\n");
    html! {
        form method="post" action=(action_url) class="inline-form" {
            (PreEscaped(csrf))
            input type="hidden" name="conf_action" value=(action);
            input type="hidden" name="mirror_id" value=(mirror_id);
            input type="hidden" name="deletion_entries" value=(encoded);
            button type="submit" { (label) }
        }
        " "
    }
}

/// One mirror's deletion block: the queue with its buttons, the preview
/// button and the applied history. Rendered above the mirror's edit form; its
/// actions are Owner-only by the same gate as that form (`needs_owner_tier`).
pub(super) fn render_deletions(
    repo_name: &str,
    mirror: &ExternalMirror,
    records: &[PendingDeletion],
    archived: bool,
    csrf: &str,
    locale: gitquarry_i18n::Locale,
) -> Html {
    use gitquarry_i18n::web::repo_settings as t;
    let action_url = repo_link(repo_name, "settings", "").to_string();
    let queue: Vec<&PendingDeletion> = records.iter().filter(|r| !r.status.is_record()).collect();
    let history: Vec<&PendingDeletion> = records.iter().filter(|r| r.status.is_record()).collect();
    let to_approve: Vec<&PendingDeletion> = queue
        .iter()
        .copied()
        .filter(|r| r.status == PendingStatus::Pending)
        .collect();
    let to_discard: Vec<&PendingDeletion> = queue
        .iter()
        .copied()
        .filter(|r| r.status != PendingStatus::Cancelled)
        .collect();
    html! {
        div class="mirror-deletions" {
            h5 { (t::deletions_pending_heading(locale)) }
            @if queue.is_empty() {
                p class="muted" { em { (t::deletions_pending_none(locale)) } }
            } @else {
                div class="scroll-x" {
                table class="list" {
                    tr {
                        th { (t::deletions_header_ref(locale)) }
                        th { (t::deletions_header_side(locale)) }
                        th { (t::deletions_header_sha(locale)) }
                        th { (t::deletions_header_status(locale)) }
                    }
                    @for record in &queue {
                        tr {
                            @match record.release_target() {
                                None => {
                                    td { code { (record.ref_name) } }
                                    td { (side_text(record.side, locale)) }
                                    td { code { (gitquarry_core::validate::short_sha(&record.expected_sha)) } }
                                }
                                Some(target) => {
                                    td { (release_text(target.tag, target.asset, locale)) }
                                    td { (side_text(record.side, locale)) }
                                    td title=(target.precondition) { code { (short_precondition(target.precondition)) } }
                                }
                            }
                            td { (status_text(record.status, locale)) }
                        }
                    }
                }
                }
                @if !to_approve.is_empty() && !archived {
                    (decision_form(&action_url, csrf, &mirror.id, "approve_deletions", t::deletions_approve_button(locale), &to_approve))
                }
                @if !to_discard.is_empty() {
                    (decision_form(&action_url, csrf, &mirror.id, "discard_deletions", t::deletions_discard_button(locale), &to_discard))
                }
            }
            @if mirror.deletions != RefDeletionMode::Off {
                form method="post" action=(&action_url) class="inline-form" {
                    (PreEscaped(csrf))
                    input type="hidden" name="conf_action" value="preview_deletions";
                    input type="hidden" name="mirror_id" value=(mirror.id);
                    button type="submit" { (t::deletions_preview_button(locale)) }
                }
            }
            h5 { (t::deletions_applied_heading(locale)) }
            @if history.is_empty() {
                p class="muted" { em { (t::deletions_applied_none(locale)) } }
            } @else {
                div class="scroll-x" {
                table class="list" {
                    tr {
                        th { (t::deletions_header_ref(locale)) }
                        th { (t::deletions_header_side(locale)) }
                        th { (t::deletions_header_sha(locale)) }
                        th { (t::deletions_header_deleted_at(locale)) }
                        th { (t::deletions_header_by(locale)) }
                        th {}
                    }
                    @for record in &history {
                        tr {
                            td { code { (record.ref_name) } }
                            td { (side_text(record.side, locale)) }
                            td { code { (gitquarry_core::validate::short_sha(&record.expected_sha)) } }
                            td { (record.created_at) }
                            td { (record.decided_by.as_deref().unwrap_or("")) }
                            td {
                                @if restorable(mirror, record) && !archived {
                                    form method="post" action=(&action_url) class="inline-form" {
                                        (PreEscaped(csrf))
                                        input type="hidden" name="conf_action" value="restore_deletion";
                                        input type="hidden" name="mirror_id" value=(mirror.id);
                                        input type="hidden" name="restore_side" value=(record.side.as_str());
                                        input type="hidden" name="restore_ref" value=(record.ref_name);
                                        input type="hidden" name="restore_sha" value=(record.expected_sha);
                                        input type="text" name="restore_as" autocomplete="off" aria-label=(t::deletions_restore_as_label(locale)) placeholder=(t::deletions_restore_as_label(locale));
                                        " "
                                        button type="submit" { (t::deletions_restore_button(locale)) }
                                    }
                                } @else if record.status == PendingStatus::Restored {
                                    span class="muted" { (t::deletions_restored_label(locale, record.restored_by.as_deref().unwrap_or(""))) }
                                } @else if on_former_remote(mirror, record) {
                                    span class="muted" { (t::deletions_former_remote_label(locale)) }
                                } @else if !restorable(mirror, record) {
                                    span class="muted" { (t::deletions_expired_label(locale)) }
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
