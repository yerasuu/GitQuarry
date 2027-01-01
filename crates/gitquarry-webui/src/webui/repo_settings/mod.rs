//! A single repo's "settings" tab:
//! - description/visibility (`<repo>/.conf/config.json` — `owner` lives in
//!   the same object but isn't editable here: it's always derived from the
//!   repo's own namespace, see [`general::save_conf`]. Actually changing who
//!   a repo belongs to means moving it, see [`move_repo::move_repo`]).
//! - default branch (`Manifest::head`, not `RepoConfig` — see
//!   [`default_branch::save_default_branch`]).
//! - per-user ssh:// permissions — a Pijul-Nest-style grid, adapted to what
//!   git actually has: no discussions/channels/tags, no "everybody" row
//!   (ssh:// always requires an authorized pubkey), just the five
//!   [`gitquarry_core::auth::entities::Permission`] tiers per user, same enum
//!   [`gitquarry_core::auth::access`] already uses.
//! - deleting the repo outright (irreversible, gated by typing the repo's
//!   full name — see [`danger_zone::render_delete_repo_form`]).
//!
//! Split out of [`crate::settings`] (server-wide settings) because it's a
//! per-repo concern with its own gate call ([`require_repo_authority`],
//! which — unlike [`crate::settings::web::require_admin`] — also lets a
//! `Maintainer`/`Owner`-tier grant on this one repo through, not just
//! global admins) despite living behind the same `POST /{repo}` route as
//! the rest of [`super::repo`]'s views.
//!
//! One file per sub-form (mirrors the layout `gitquarry_core::git::browse`
//! uses for its own per-concern split), each its own `?view=settings_<id>`
//! page (`settings_sections`, the sidebar in [`render_settings_section`]) —
//! the general/description
//! section alone keeps the bare `?view=settings` id, both because it's the
//! first tab and because it's also `header_bar`'s own top-level "Settings"
//! tab target. All wired together by [`handler_repo_conf_post`] (the single
//! `POST` dispatcher every sub-form still shares — one route, same as
//! before, only the *response* narrowed from all 13 sections to whichever
//! one owns the action that just posted) and [`render_settings_section`]
//! (assembles one section's sub-nav + markup, called by both that POST
//! handler and `repo::handler_repo`'s own GET dispatch).

mod authority;
mod close_issues;
mod danger_zone;
mod default_branch;
mod general;
mod issue_fields;
mod labels;
mod lfs_limit;
mod mirror_deletions;
mod mirror_diff;
mod mirror_force;
mod mirror_notice;
mod mirrors;
mod move_repo;
mod permissions;
mod protected_branches;
mod protected_tags;
mod publish_mirrors;
mod release_status;
mod release_trash;
mod require_signed_commits;
mod required_reviewers;
mod section;
mod submit;
mod topics;
mod webhooks;
mod workflow;

use super::{AppError, Flash, repo_link, url_encode};
use crate::auth::web::reauth;
pub(crate) use authority::{Authority, hidden_by_deletion, require_repo_authority};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_core::storage::remote::Manifest;
use maud::{Html, html};
/// Re-exported so `webui::repo`'s own GET handler (a sibling module, not a
/// descendant of this one) can fetch the same data
/// [`handler_repo_conf_post`] does without `mirrors` itself needing to be
/// anything but private — same "cross into a submodule only through a
/// `pub(crate)` item right here" convention every other name reaching
/// outside this module already follows.
pub(crate) use mirror_deletions::fetch_deletion_records;
pub(crate) use mirror_force::fetch_forced_records;
pub(crate) use mirrors::fetch_mr_links_by_mirror;
pub(crate) use move_repo::MoveTargets;
pub(crate) use publish_mirrors::list_publish_mirrors;
pub(crate) use release_status::{fetch_release_links, render_linked_mirrors};
pub(crate) use release_trash::fetch_release_trash;
pub(crate) use required_reviewers::fetch_reviewers_without_grant;
pub(crate) use section::{OpenSections, mirrors_on_replica, render_settings_section};
pub(crate) use submit::handler_repo_conf_post;
pub(crate) use webhooks::{DeliveryLog, fetch_delivery_log};

/// The page of `section`, to come back to from the provider: with `log`, the
/// deliveries it lists. `section` may be whatever a `?view=` said.
pub(crate) fn section_url(repo: &str, section: &str, log: Option<&DeliveryLog>) -> String {
    match log {
        Some(log) => log.url(repo),
        None => repo_link(repo, &url_encode(section), "").to_string(),
    }
}

/// What every sub-form that asks who is there needs beside its own data.
#[derive(Clone, Copy)]
pub(crate) struct FormChrome<'a> {
    pub(crate) csrf: &'a str,
    pub(crate) confirm: &'a reauth::Control,
    pub(crate) locale: gitquarry_i18n::Locale,
}

/// The control sits inside its `label`, so `.field`'s full-width rule for
/// direct children doesn't stretch the box.
fn checkbox(name: &str, checked: bool, text: &str) -> Html {
    html! {
        div class="field" {
            label {
                input type="checkbox" name=(name) value="1" checked[checked];
                " " (text)
            }
        }
    }
}

/// The remote a refused mirror form shows again: the one typed, or `stored` if
/// that may hold a credential before an `@`, which no response carries back.
fn typed_remote<'a>(form: &'a RepoConfForm, stored: &'a str) -> &'a str {
    if form.remote_url.contains('@') {
        stored
    } else {
        &form.remote_url
    }
}

/// What each `save_*` helper below reports back, instead of a
/// `Flash<'static>` directly: locale-resolved messages (the CAS conflict,
/// a translated success) are *owned* `String`s, which can't fit `Flash`'s
/// borrowed `&str` — so the actual `Flash` is only built once, in
/// [`handler_repo_conf_post`], where those strings already live long
/// enough to be borrowed from.
enum FlashOutcome {
    Ok(String),
    Conflict,
    Invalid(String),
}

/// Whether `me` is shown every confidential issue of the repo, and so may be told
/// that some issue has a state, a priority or a kind. Changing the settings doesn't
/// take it: an instance administrator, or the operator before any login exists (no
/// `me`), may hold no role in the repo.
async fn shown_every_issue(ctx: &AppContext, resolved: &ResolvedRepo, me: Option<&User>) -> Result<bool, AppError> {
    let Some(me) = me else {
        return Ok(false);
    };
    let viewer = access::session_viewer(ctx.backend().as_ref(), &ctx.cipher, me, &resolved.uid).await?;
    Ok(viewer.sees_confidential())
}

/// A failure to ask the tracker which entries issues use.
#[cfg(feature = "tracker")]
fn tracker_error(e: anyhow::Error) -> AppError {
    crate::webui::tracker_client::app_error(e)
}

#[cfg(not(feature = "tracker"))]
fn tracker_error(e: anyhow::Error) -> AppError {
    AppError::from(e)
}

#[derive(serde::Deserialize)]
pub(crate) struct RepoConfForm {
    /// `"save_conf"` (default — the description/visibility form below
    /// doesn't send this field at all) or one of `set_perm`/`set_topics`/
    /// `delete_repo`/... (every other sub-form on this page). One
    /// `POST /{repo}` handles all of them so the settings tab stays a
    /// single route, same convention `/_users` uses for its own actions.
    ///
    /// Wire name `conf_action`, not `action`: `permissions.rs`'s `set_perm`
    /// forms and `mirrors.rs`'s `sync_mirror_now`/`delete_mirror` forms are
    /// `data-async` -- `HTMLFormElement` is `[OverrideBuiltins]`, so a
    /// control literally named `action` shadows the form's own `.action`
    /// IDL property, and `style/app.js`'s `fetchFragment(form.action, ...)`
    /// got the `<input>` element instead of the URL, 404-ing. Every sub-form
    /// under `repo_settings/` shares this one struct/field, so the rename
    /// applies even to the plain (non-`data-async`) ones for consistency.
    #[serde(default, rename = "conf_action")]
    action: String,
    #[serde(default)]
    csrf: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    visibility: String,
    /// Only read by `save_conf` — checkbox, present ("1") only if checked.
    #[serde(default)]
    archived: String,
    /// Only read by `save_conf` — checkbox, present ("1") only if checked.
    #[serde(default)]
    is_template: String,
    /// Only read by `set_perm`.
    #[serde(default)]
    username: String,
    /// Only read by `set_perm`: one of the five `Permission` tier names, or
    /// `"none"` (clears the explicit entry — falls back to that user's own
    /// `*` default, if any, same as any other repo they haven't listed).
    #[serde(default)]
    perm: String,
    /// What `reauth::confirm_access_change` checks, for the actions that give
    /// somebody access or send the repo's contents somewhere.
    #[serde(default)]
    reauth: String,
    /// A branch name (no `refs/heads/` prefix) — only read by
    /// `set_default_branch`.
    #[serde(default)]
    branch: String,
    /// Comma-separated branch names — only read by `set_protected_branches`.
    #[serde(default)]
    protected: String,
    /// Comma-separated tag names — only read by `set_protected_tags`.
    #[serde(default)]
    protected_tags: String,
    /// Comma-separated branch names — only read by `set_require_signed_commits`.
    #[serde(default)]
    signed_required: String,
    /// Comma-separated topic labels — only read by `set_topics`.
    #[serde(default)]
    topics: String,
    /// Comma-separated usernames — only read by `set_required_reviewers`.
    #[serde(default)]
    required_reviewers: String,
    /// `default_branch` or `any_branch` — only read by `set_close_issues_on`.
    #[serde(default)]
    close_issues_on: String,
    /// `"name:#color, name:#color, ..."` — only read by `set_labels`.
    #[serde(default)]
    labels: String,
    /// One `id | name` or `id | name | terminal` line per state — only read
    /// by `set_workflow_states`.
    #[serde(default)]
    workflow_states: String,
    /// One `id | name` line per entry — only read by `set_issue_priorities`.
    #[serde(default)]
    issue_priorities: String,
    /// One `id | name` line per entry — only read by `set_issue_kinds`.
    #[serde(default)]
    issue_kinds: String,
    /// `gitquarry_core::mirror::gc::parse_size` syntax (`"50M"`) — only read by
    /// `set_lfs_max_blob_size`. Empty clears it (feature off for this repo).
    #[serde(default)]
    lfs_max_blob_size: String,
    /// Only read by `delete_repo`/`purge_repo`/`move_repo`: has to equal the
    /// repo's full (pre-move) name exactly, or the action is refused —
    /// typing it out is the only friction between clicking a button and an
    /// irreversible `DeleteObjects`, or every existing clone URL breaking.
    #[serde(default)]
    confirm_name: String,
    /// Only read by `move_repo`: the destination's namespace (an existing
    /// username or group — same rule as `owner`) and the repo-local part
    /// of its new name.
    #[serde(default)]
    new_namespace: String,
    #[serde(default)]
    new_local_name: String,
    /// Only read by `move_repo`: checkbox, present ("1") only if checked.
    #[serde(default)]
    drop_grants: String,
    /// Only read by `edit_mirror`/`delete_mirror`/`sync_mirror_now` and the
    /// deletion actions (`approve_deletions`, `discard_deletions`,
    /// `restore_deletion`, `preview_deletions`).
    #[serde(default)]
    mirror_id: String,
    /// Only read by `approve_deletions`/`discard_deletions`: one
    /// `<side> <sha> <ref>` line per queued deletion the page showed.
    #[serde(default)]
    deletion_entries: String,
    /// Only read by `restore_deletion` and `restore_mirror_force`: the side,
    /// ref and sha of the record the clicked row showed.
    #[serde(default)]
    restore_side: String,
    #[serde(default)]
    restore_ref: String,
    #[serde(default)]
    restore_sha: String,
    /// Only read by `restore_deletion`: the name to restore under, empty for
    /// the record's own.
    #[serde(default)]
    restore_as: String,
    /// Only read by `restore_release_trash`/`purge_release_trash`: the trash
    /// record's id, and for a purge the same id typed back.
    #[serde(default)]
    trash_id: String,
    #[serde(default)]
    trash_confirm: String,
    /// Only read by `view_mirror_diff`: the full ref name, the two shas a
    /// panel already showed (empty on the first view), each side's commit
    /// page offset, and the side and path of one file's diff.
    #[serde(default)]
    diff_ref: String,
    #[serde(default)]
    diff_local_sha: String,
    #[serde(default)]
    diff_remote_sha: String,
    #[serde(default)]
    diff_local_offset: String,
    #[serde(default)]
    diff_remote_offset: String,
    #[serde(default)]
    diff_side: String,
    #[serde(default)]
    diff_path: String,
    /// Only read by `preview_mirror_force`/`apply_mirror_force`: the full ref
    /// name, `local_wins` or `remote_wins`, and the two shas the difference
    /// panel showed.
    #[serde(default)]
    force_ref: String,
    #[serde(default)]
    force_direction: String,
    #[serde(default)]
    force_local_sha: String,
    #[serde(default)]
    force_remote_sha: String,
    /// Only read by `apply_mirror_force`: the ref name as the user typed it,
    /// and the default branch's own confirmation (checkbox, "1" if checked).
    #[serde(default)]
    force_confirm_ref: String,
    #[serde(default)]
    force_confirm_head: String,
    /// Only read by `delete_mirror`: "1" from the confirmation panel, the
    /// user's consent to purge records that can still restore a ref.
    #[serde(default)]
    confirm_purge: String,
    /// Only read by `edit_mirror` — CAS guard, same role `confirm_name`
    /// plays for delete/move but for concurrency instead of confirmation.
    #[serde(default)]
    mirror_etag: String,
    /// Only read by `add_mirror`/`edit_mirror`.
    #[serde(default)]
    remote_url: String,
    /// Only read by `add_mirror`/`edit_mirror` — empty on an edit means
    /// "keep the currently stored token", never "clear it" (there's no way
    /// to have an enabled mirror with no token at all).
    #[serde(default)]
    token: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    direction: String,
    #[serde(default)]
    label: String,
    /// Only read by `add_mirror`/`edit_mirror` — checkbox, present ("1")
    /// only if checked.
    #[serde(default)]
    mirror_enabled: String,
    /// Only read by `add_mirror`/`edit_mirror` — checkbox, present ("1")
    /// only if checked. Track B opt-in, see `ExternalMirror::sync_merge_requests`.
    #[serde(default)]
    sync_merge_requests: String,
    /// Only read by `add_mirror`/`edit_mirror` — checkbox, present ("1")
    /// only if checked. Release-phase opt-in, see `ExternalMirror::sync_releases`.
    #[serde(default)]
    sync_releases: String,
    /// Only read by `add_mirror`/`edit_mirror` — comma-separated, same
    /// convention as the repo-settings protected-branches field. See
    /// `ExternalMirror::branch_patterns`.
    #[serde(default)]
    branch_patterns: String,
    /// The fields below up to `on_diverge_assets` are only read by
    /// `add_mirror`/`edit_mirror`; see the `ExternalMirror` field of the same
    /// name. Comma-separated, like `branch_patterns`.
    #[serde(default)]
    tag_patterns: String,
    /// `off`/`confirm`/`auto`; anything else, or absent, is `off`.
    #[serde(default)]
    deletions: String,
    /// Checkbox, present ("1") only if checked.
    #[serde(default)]
    move_tags: String,
    /// Empty means the default cap.
    #[serde(default)]
    max_deletions_per_run: String,
    /// Empty means the default of 30 days.
    #[serde(default)]
    applied_retention_days: String,
    /// Empty means the default of 30 days, 0 never. Absent keeps what the
    /// mirror has: read as empty, a page loaded before the field existed
    /// would turn on the purge of a mirror set to never.
    #[serde(default)]
    release_trash_retention_days: Option<String>,
    /// Empty means the default priority.
    #[serde(default)]
    sync_priority: String,
    /// `manual`/`local_wins`/`remote_wins`/`newest_wins`; anything else, or
    /// absent, is `manual`.
    #[serde(default)]
    on_diverge_branches: String,
    #[serde(default)]
    on_diverge_tags: String,
    #[serde(default)]
    on_diverge_releases: String,
    #[serde(default)]
    on_diverge_assets: String,
    /// Only read by `edit_publish_mirror`/`delete_publish_mirror`/
    /// `preview_publish_mirror`/`publish_mirror_now`.
    #[serde(default)]
    publish_mirror_id: String,
    /// Only read by `edit_publish_mirror` — its CAS guard.
    #[serde(default)]
    publish_mirror_etag: String,
    /// The fields below are only read by `add_publish_mirror`/
    /// `edit_publish_mirror` (`label`/`remote_url` above are shared with the
    /// external-mirror form). Multi-line ones take one entry per line.
    #[serde(default)]
    publish_mode: String,
    #[serde(default)]
    publish_include: String,
    #[serde(default)]
    publish_exclude: String,
    /// Checkbox, present ("1") only if checked.
    #[serde(default)]
    publish_exclude_submodules: String,
    /// Checkbox, present ("1") only if checked.
    #[serde(default)]
    publish_strip_empty_dirs: String,
    /// Comma-separated.
    #[serde(default)]
    publish_branches: String,
    /// Comma-separated.
    #[serde(default)]
    publish_tags: String,
    /// `private public [name]` per line.
    #[serde(default)]
    publish_identities: String,
    #[serde(default)]
    publish_unmapped: String,
    #[serde(default)]
    publish_spdx: String,
    /// `sha [path]` per line.
    #[serde(default)]
    publish_secret_allowlist: String,
    /// `PublishMirror::mode`; `publish_mode` above is the filter's.
    #[serde(default)]
    publish_run_mode: String,
    #[serde(default)]
    publish_publisher_name: String,
    #[serde(default)]
    publish_publisher_email: String,
    /// Checkbox, present ("1") only if checked: bumps
    /// `PublishMirror::filter_epoch`, the confirmation a change to a
    /// history mirror's output needs.
    #[serde(default)]
    publish_confirm_epoch_bump: String,
    /// Only read by `edit_webhook`/`rotate_webhook_secret`/`delete_webhook`/
    /// `redeliver_webhook`.
    #[serde(default)]
    webhook_id: String,
    /// Only read by `redeliver_webhook`.
    #[serde(default)]
    delivery_id: String,
    /// The fields below are only read by `add_webhook`/`edit_webhook`. One
    /// checkbox per event, present ("1") only if checked: a urlencoded form
    /// can't carry a list into one field here.
    #[serde(default)]
    webhook_url: String,
    #[serde(default)]
    webhook_push: String,
    #[serde(default)]
    webhook_issue: String,
    #[serde(default)]
    webhook_merge_request: String,
    #[serde(default)]
    webhook_merge_request_updated: String,
    #[serde(default)]
    webhook_merge_request_comment: String,
    #[serde(default)]
    webhook_merge_request_review: String,
    /// Only read by `edit_webhook`. Checkbox, present ("1") only if checked.
    #[serde(default)]
    webhook_active: String,
    /// Only read by `add_webhook`; empty generates one.
    #[serde(default)]
    webhook_secret: String,
}

/// Namespace choices the settings forms offer; see [`MoveTargets`].
pub(crate) struct Namespaces<'a> {
    pub move_targets: &'a MoveTargets,
}

/// `manifest`/`granted` always travel together into [`render_settings_section`]
/// too — this repo's own live branch list and its own permission grants —
/// bundled for the same reason [`Namespaces`] is: one struct slot instead of
/// two more positional params clippy's `too_many_arguments` would flag.
pub(crate) struct RepoState<'a> {
    pub manifest: &'a Manifest,
    pub granted: &'a gitquarry_wire::PartialListing<(User, Permission)>,
    /// See `required_reviewers::fetch_reviewers_without_grant`.
    pub reviewers_without_grant: &'a std::collections::BTreeSet<String>,
    /// Each mirror with its current etag — the edit form's CAS guard, see
    /// `mirrors::render_mirror_form`.
    pub mirrors: &'a [(gitquarry_mirror_external::access::ExternalMirror, String)],
    /// `gitquarry_mirror_external::domain::unfinished_deletions`.
    pub unfinished_mirror_deletions: &'a std::collections::BTreeSet<String>,
    /// Track B: every mirror's linked MRs, keyed by mirror id — see
    /// `mirrors::fetch_mr_links_by_mirror`.
    pub mr_links: &'a std::collections::HashMap<String, Vec<gitquarry_mirror_external::access::ExternalPrLink>>,
    /// Every mirror's deletion queue and applied history, keyed by mirror
    /// id — see `mirror_deletions::fetch_deletion_records`.
    pub deletion_records:
        &'a std::collections::HashMap<String, Vec<gitquarry_mirror_external::deletion::PendingDeletion>>,
    /// Every mirror's forced overwrites, keyed by mirror id — see
    /// `mirror_force::fetch_forced_records`.
    pub forced_records: &'a std::collections::HashMap<String, Vec<gitquarry_mirror_external::force::ForcedOverwrite>>,
    /// Every release-syncing mirror's release links, keyed by mirror id --
    /// see `release_status::fetch_release_links`.
    pub release_links:
        &'a std::collections::HashMap<String, Vec<gitquarry_mirror_external::release_link::ExternalReleaseLink>>,
    /// The repo's release trash, newest records included: it belongs to the
    /// repo, not to a mirror, but is the mirrors' release deletions that fill it.
    pub release_trash: &'a [gitquarry_core::storage::remote::TrashEntry],
    /// Each publish mirror with its etag, the edit form's CAS guard.
    pub publish_mirrors: &'a publish_mirrors::ListedPublishMirrors,
    /// See [`mirrors_on_replica`].
    pub on_replica: bool,
    pub webhooks: &'a [gitquarry_core::webhooks::Webhook],
    /// Set on a webhook's deliveries page, which the webhooks section then
    /// shows instead of its list.
    pub webhook_deliveries: Option<&'a DeliveryLog>,
}

/// `csrf`/`message`/`locale` bundled so [`render_settings_section`] doesn't
/// cross clippy's `too_many_arguments` now that `locale` (needed once its
/// sub-forms became locale-aware) would have been the 8th positional param —
/// same reasoning as [`Namespaces`]/[`RepoState`] and `groups::PageChrome`.
pub(crate) struct PageChrome<'a> {
    pub csrf: &'a str,
    pub(crate) message: Option<Flash<'a>>,
    /// The preview a `preview_publish_mirror` click just computed, shown in
    /// that one response only: it is never stored.
    pub(crate) publish_preview: Option<&'a publish_mirrors::ShownPreview>,
    /// The difference a `view_mirror_diff` click just computed, shown in that
    /// one response only, like `publish_preview`.
    pub(crate) mirror_diff: Option<&'a mirror_diff::ShownDiff>,
    /// The forced-sync preview a `preview_mirror_force` click just computed,
    /// shown in that one response only, like `mirror_diff`.
    pub(crate) mirror_force: Option<&'a mirror_force::ShownForce>,
    /// The confirmation a refused `delete_mirror` asks for, shown in that one
    /// response only, like `mirror_force`.
    pub(crate) mirror_delete: Option<&'a mirrors::ShownMirrorDelete>,
    /// The secret an `add_webhook` or `rotate_webhook_secret` just
    /// generated, shown in that one response only and never again.
    pub(crate) webhook_secret: Option<&'a webhooks::ShownSecret>,
    /// How the forms that need it ask who is there.
    pub(crate) confirm: &'a reauth::Control,
    /// Whether to offer purging a deleted repo, which only an admin may do.
    pub(crate) may_purge: bool,
    /// What the sidebar links.
    pub(crate) open: OpenSections,
    /// `Some(&form)` only when the just-submitted action was rejected or
    /// hit a CAS conflict — lets whichever single sub-form actually failed
    /// re-render the user's own typed values instead of the stale stored
    /// ones. See [`handler_repo_conf_post`]'s own comment on why this can't
    /// just always be `Some`.
    pub retry: Option<&'a RepoConfForm>,
    pub locale: gitquarry_i18n::Locale,
}
