//! The per-release status of a mirror with `sync_releases` on: tag, state,
//! last error and next retry. Read-only; the pass that writes this state is
//! `gitquarry_mirror_external::releases`'.
//!
//! The state per tag is `ExternalMirror::release_status`; a retry time and a
//! failure that has not reached it yet are on the tag's
//! `ExternalReleaseLink`, so a tag with only a link still shows as pending.

use crate::webui::repo_link;
use anyhow::Result;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access::can_manage_repo_members_for;
use gitquarry_core::auth::entities::User;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::release_status as t;
use gitquarry_mirror_external::access::{ExternalMirror, ReleaseSyncState};
use gitquarry_mirror_external::git_remote::redact_url;
use gitquarry_mirror_external::release_link::{ExternalReleaseLink, get_release_link, list_release_links};
use gitquarry_mirror_external::releases::{
    AssetReason, AssetSkip, MAX_ASSET_STATUS_PER_RELEASE, OMITTED_KEY, ReleaseReason, ReleaseSide, ReleaseSkip,
};
use gitquarry_wire::time::format_unix_secs;
use maud::{Markup, html};
use std::collections::{BTreeMap, HashMap};

/// Longest error text shown per release; a forge error body can be a page.
const MAX_ERROR_CHARS: usize = 300;

/// The release links of every mirror that syncs releases, keyed by mirror id.
pub(crate) async fn fetch_release_links(
    ctx: &AppContext,
    uid: &Uid,
    mirrors: &[(ExternalMirror, String)],
) -> Result<HashMap<String, Vec<ExternalReleaseLink>>> {
    let mut by_mirror = HashMap::new();
    for (mirror, _etag) in mirrors.iter().filter(|(m, _)| m.sync_releases) {
        let links = list_release_links(ctx.backend().as_ref(), &ctx.cipher, uid, &mirror.id).await?;
        by_mirror.insert(mirror.id.clone(), links);
    }
    Ok(by_mirror)
}

/// An error text is the forge's or git's own and may echo a credentialed URL
/// or the mirror's token; both go before it reaches a page.
fn redacted(text: &str, mirror: &ExternalMirror) -> String {
    let token = mirror.token.expose();
    let text = redact_url(text);
    let text = if token.is_empty() {
        text
    } else {
        text.replace(token, "<redacted>")
    };
    text.chars().take(MAX_ERROR_CHARS).collect()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Tags and asset names are free text; hex keeps the element id a valid, collision-free token.
fn hex_id(text: &str) -> String {
    text.bytes().map(|b| format!("{b:02x}")).collect()
}

fn release_skip_text(skip: ReleaseSkip, locale: Locale) -> String {
    match skip {
        ReleaseSkip::TagNotSynced => t::reason_tag_not_synced(locale),
        ReleaseSkip::Direction(ReleaseSide::Remote) => t::reason_no_push(locale),
        ReleaseSkip::Direction(ReleaseSide::Local) => t::reason_no_pull(locale),
        ReleaseSkip::DeletedOn(ReleaseSide::Remote) => t::reason_deleted_remote(locale),
        ReleaseSkip::DeletedOn(ReleaseSide::Local) => t::reason_deleted_local(locale),
        ReleaseSkip::DeletionNeedsConfirm => t::reason_needs_confirm(locale),
        ReleaseSkip::DeletionCancelled => t::reason_cancelled(locale),
        ReleaseSkip::DeletionBlocked => t::reason_blocked(locale),
        ReleaseSkip::HiddenDraft => t::reason_hidden_draft(locale),
        ReleaseSkip::Immutable => t::reason_immutable(locale),
        ReleaseSkip::TooLarge => t::reason_text_too_large(locale),
        ReleaseSkip::Unrepresentable => t::reason_unrepresentable(locale),
    }
}

fn asset_skip_text(skip: AssetSkip, locale: Locale) -> String {
    match skip {
        AssetSkip::TooLarge => t::reason_asset_too_large(locale),
        AssetSkip::TooMany => t::reason_too_many(locale),
        AssetSkip::InvalidName => t::reason_invalid_name(locale),
        AssetSkip::OverQuota => t::reason_over_quota(locale),
        AssetSkip::Deferred => t::reason_deferred(locale),
        AssetSkip::Direction(ReleaseSide::Remote) => t::reason_no_push(locale),
        AssetSkip::Direction(ReleaseSide::Local) => t::reason_no_pull(locale),
        AssetSkip::DeletedOn(ReleaseSide::Remote) => t::reason_deleted_remote(locale),
        AssetSkip::DeletedOn(ReleaseSide::Local) => t::reason_deleted_local(locale),
        AssetSkip::DeletionNeedsConfirm => t::reason_needs_confirm(locale),
        AssetSkip::DeletionCancelled => t::reason_cancelled(locale),
        AssetSkip::DeletionBlocked => t::reason_blocked(locale),
        AssetSkip::Immutable => t::reason_immutable(locale),
        AssetSkip::Signature => t::reason_signature(locale),
        AssetSkip::NameTaken => t::reason_name_taken(locale),
        AssetSkip::NoBinaryAssets => t::reason_no_binary_assets(locale),
    }
}

/// A skipped state's `data-state` and its reason in the page's language;
/// `None` for a text the engine no longer writes, shown as it was stored.
fn release_reason(text: &str, locale: Locale) -> Option<(&'static str, String)> {
    Some(match ReleaseReason::of(text)? {
        ReleaseReason::Conflict => ("conflict", t::reason_conflict(locale)),
        ReleaseReason::DeleteConflict => ("conflict", t::reason_delete_conflict(locale)),
        ReleaseReason::Skip(skip) => {
            let state = match skip {
                ReleaseSkip::TagNotSynced => "tag_not_synced",
                ReleaseSkip::Immutable => "immutable",
                _ => "skipped",
            };
            (state, release_skip_text(skip, locale))
        }
    })
}

/// As [`release_reason`], for one asset.
fn asset_reason(text: &str, locale: Locale) -> Option<(&'static str, String)> {
    Some(match AssetReason::of(text)? {
        AssetReason::Conflict => ("conflict", t::reason_conflict(locale)),
        AssetReason::DeleteConflict => ("conflict", t::reason_delete_conflict(locale)),
        AssetReason::Skip(skip) => {
            let state = if skip == AssetSkip::Immutable {
                "immutable"
            } else {
                "skipped"
            };
            (state, asset_skip_text(skip, locale))
        }
    })
}

type Reason = fn(&str, Locale) -> Option<(&'static str, String)>;

/// A state's `data-state` and the text beside it.
fn state_and_reason(
    state: &ReleaseSyncState,
    reason: Reason,
    mirror: &ExternalMirror,
    locale: Locale,
) -> (&'static str, Option<String>) {
    match state {
        ReleaseSyncState::InSync => ("in_sync", None),
        ReleaseSyncState::Skipped(text) => {
            let (state, text) = reason(text, locale).unwrap_or_else(|| ("skipped", redacted(text, mirror)));
            (state, Some(text))
        }
        ReleaseSyncState::Error(message) => ("error", Some(redacted(message, mirror))),
    }
}

fn state_label(state: &str, locale: Locale) -> String {
    match state {
        "in_sync" => t::state_in_sync(locale),
        "error" => t::state_error(locale),
        "conflict" => t::state_conflict(locale),
        "tag_not_synced" => t::state_tag_not_synced(locale),
        "immutable" => t::state_immutable(locale),
        "pending" => t::state_pending(locale),
        _ => t::state_skipped(locale),
    }
}

/// The mirrors a release is synced with, by name, on the release's own page.
/// Only for who may manage them: a label or a host can be private. The
/// mirrors tab opens to admins alone, so only they get a link to it.
pub(crate) async fn render_linked_mirrors(
    ctx: &AppContext,
    uid: &Uid,
    repo_name: &str,
    tag: &str,
    user: Option<&User>,
    locale: Locale,
) -> Result<Markup> {
    let Some(user) = user else {
        return Ok(html! {});
    };
    let backend = ctx.backend();
    if !can_manage_repo_members_for(backend.as_ref(), &ctx.cipher, &user.username, repo_name).await? {
        return Ok(html! {});
    }
    let mut linked = Vec::new();
    for mirror in gitquarry_mirror_external::domain::list(ctx, uid).await? {
        if !mirror.sync_releases {
            continue;
        }
        let (link, _etag) = get_release_link(backend.as_ref(), &ctx.cipher, uid, &mirror.id, tag).await?;
        if link.is_some_and(|l| !l.local_digest.is_empty() && !l.remote_digest.is_empty()) {
            linked.push(mirror);
        }
    }
    Ok(html! {
        @if !linked.is_empty() {
            p class="muted" id="release-mirrors" {
                (t::linked_mirrors(locale)) ": "
                @for (i, mirror) in linked.iter().enumerate() {
                    @if i > 0 { ", " }
                    span data-mirror-id=(mirror.id) {
                        @if user.is_admin {
                            a href=(repo_link(repo_name, "settings_mirrors", "")) { (mirror.display_name()) }
                        } @else {
                            (mirror.display_name())
                        }
                    }
                }
            }
        }
    })
}

fn render_asset_status(mirror: &ExternalMirror, tag: &str, locale: Locale) -> Markup {
    let Some(assets) = mirror.release_asset_status.get(tag).filter(|a| !a.is_empty()) else {
        return html! {};
    };
    let id = &mirror.id;
    let tag_id = hex_id(tag);
    // The empty key is the engine's English "N more assets" summary; the page words it itself.
    let summarised = assets.contains_key(OMITTED_KEY);
    html! {
        div id=(format!("mirror-{id}-assets-{tag_id}")) data-tag=(tag) {
            strong { (t::assets_heading(locale)) " " code { (tag) } }
            table class="list" id=(format!("mirror-{id}-asset-status-{tag_id}")) {
                tr {
                    th { (t::header_asset(locale)) }
                    th { (t::header_state(locale)) }
                    th { (t::header_error(locale)) }
                }
                @for (name, state) in assets.iter().filter(|(n, _)| n.as_str() != OMITTED_KEY).take(MAX_ASSET_STATUS_PER_RELEASE) {
                    @let (kind, reason) = state_and_reason(state, asset_reason, mirror, locale);
                    tr id=(format!("mirror-{id}-asset-{tag_id}-{}", hex_id(name))) data-asset=(name) data-state=(kind) {
                        td { code { (name) } }
                        td { span class=(if kind == "error" { "badge danger" } else { "badge warn" }) { (state_label(kind, locale)) } }
                        td { @if let Some(reason) = reason { span class="muted" { (reason) } } }
                    }
                }
            }
            @if summarised {
                p class="muted" id=(format!("mirror-{id}-assets-more-{tag_id}")) { em { (t::assets_more(locale)) } }
            }
        }
    }
}

struct Row<'a> {
    state: &'static str,
    error: Option<String>,
    link: Option<&'a ExternalReleaseLink>,
}

fn rows<'a>(
    mirror: &'a ExternalMirror,
    links: &'a [ExternalReleaseLink],
    locale: Locale,
) -> BTreeMap<&'a str, Row<'a>> {
    let by_tag: BTreeMap<&str, &ExternalReleaseLink> = links.iter().map(|l| (l.tag.as_str(), l)).collect();
    let mut rows = BTreeMap::new();
    for (tag, state) in &mirror.release_status {
        let link = by_tag.get(tag.as_str()).copied();
        let (state, reason) = state_and_reason(state, release_reason, mirror, locale);
        let error = reason.or_else(|| {
            let last_error = link.and_then(|l| l.last_error.as_deref());
            last_error.map(|e| redacted(e, mirror))
        });
        rows.insert(tag.as_str(), Row { state, error, link });
    }
    for link in links {
        if link.last_error.is_some() || link.retry_after > 0 {
            rows.entry(link.tag.as_str()).or_insert_with(|| Row {
                state: "pending",
                error: link.last_error.as_deref().map(|e| redacted(e, mirror)),
                link: Some(link),
            });
        }
    }
    rows
}

/// A mirror's release status table, with stable `id`s and `data-*` attributes
/// so a script or an agent can read it without parsing prose.
pub(super) fn render_release_status(mirror: &ExternalMirror, links: &[ExternalReleaseLink], locale: Locale) -> Markup {
    let rows = rows(mirror, links, locale);
    let now = now_secs();
    let id = &mirror.id;
    html! {
        div id=(format!("mirror-{id}-releases")) data-mirror-id=(id) {
            strong { (t::heading(locale)) }
            @if rows.is_empty() {
                p class="muted" { em { (t::none(locale)) } }
            } @else {
                div class="scroll-x" {
                    table class="list" id=(format!("mirror-{id}-release-status")) {
                        tr {
                            th { (t::header_tag(locale)) }
                            th { (t::header_state(locale)) }
                            th { (t::header_error(locale)) }
                            th { (t::header_retry(locale)) }
                        }
                        @for (tag, row) in &rows {
                            @let retry_after = row.link.map_or(0, |l| l.retry_after);
                            tr data-tag=(tag) data-state=(row.state) {
                                td { code { (tag) } }
                                td { span class=(match row.state {
                                    "in_sync" => "badge ok",
                                    "error" => "badge danger",
                                    _ => "badge warn",
                                }) { (state_label(row.state, locale)) } }
                                td { @if let Some(error) = &row.error { span class="muted" { (error) } } }
                                td data-retry-after=(retry_after) {
                                    @if retry_after > now {
                                        (format_unix_secs(retry_after))
                                    } @else if retry_after > 0 {
                                        (t::retry_due(locale))
                                    }
                                }
                            }
                        }
                    }
                }
                @for tag in rows.keys() {
                    (render_asset_status(mirror, tag, locale))
                }
            }
        }
    }
}

/// The sync-releases checkbox, offered only where the provider has a release
/// API. The form is never trusted for this: `validate_external_mirror`
/// refuses the combination on save.
pub(super) fn render_sync_releases_field(mirror: &ExternalMirror, supported: bool, locale: Locale) -> Markup {
    html! {
        @if supported {
            label {
                input type="checkbox" name="sync_releases" value="1" checked[mirror.sync_releases];
                " " (gitquarry_i18n::web::repo_settings::mirror_field_label_sync_releases(locale))
            }
        } @else {
            p class="hint" { (t::releases_unsupported(locale)) }
        }
    }
}
