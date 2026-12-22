//! The per-release status of a mirror with `sync_releases` on: tag, state,
//! last error and next retry. Read-only; the pass that writes this state is
//! `gitquarry_mirror_external::releases`'.
//!
//! The state per tag is `ExternalMirror::release_status`; a retry time and a
//! failure that has not reached it yet are on the tag's
//! `ExternalReleaseLink`, so a tag with only a link still shows as pending.

use anyhow::Result;
use gitquarry_core::app::AppContext;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::release_status as t;
use gitquarry_mirror_external::access::{ExternalMirror, ReleaseSyncState};
use gitquarry_mirror_external::git_remote::redact_url;
use gitquarry_mirror_external::release_link::{ExternalReleaseLink, list_release_links};
use gitquarry_mirror_external::releases::{MAX_ASSET_STATUS_PER_RELEASE, OMITTED_KEY};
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
                    @let (kind, state_text, reason) = match state {
                        ReleaseSyncState::InSync => ("in_sync", t::state_in_sync(locale), None),
                        ReleaseSyncState::Skipped(r) => ("skipped", t::state_skipped(locale), Some(r)),
                        ReleaseSyncState::Error(m) => ("error", t::state_error(locale), Some(m)),
                    };
                    tr id=(format!("mirror-{id}-asset-{tag_id}-{}", hex_id(name))) data-asset=(name) data-state=(kind) {
                        td { code { (name) } }
                        td { span class=(if kind == "error" { "badge danger" } else { "badge warn" }) { (state_text) } }
                        td { @if let Some(reason) = reason { span class="muted" { (redacted(reason, mirror)) } } }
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
    state_text: String,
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
        let (state, state_text, error) = match state {
            ReleaseSyncState::InSync => ("in_sync", t::state_in_sync(locale), None),
            ReleaseSyncState::Skipped(reason) => ("skipped", t::state_skipped(locale), Some(reason.as_str())),
            ReleaseSyncState::Error(message) => ("error", t::state_error(locale), Some(message.as_str())),
        };
        let error = error.or_else(|| link.and_then(|l| l.last_error.as_deref()));
        rows.insert(
            tag.as_str(),
            Row {
                state,
                state_text,
                error: error.map(|e| redacted(e, mirror)),
                link,
            },
        );
    }
    for link in links {
        if link.last_error.is_some() || link.retry_after > 0 {
            rows.entry(link.tag.as_str()).or_insert_with(|| Row {
                state: "pending",
                state_text: t::state_pending(locale),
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
                                }) { (row.state_text) } }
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
