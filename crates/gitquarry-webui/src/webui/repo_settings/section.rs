//! The settings tab: its sidebar and the section `?view=` picks.

use super::authority::hidden_by_deletion;
use super::{FormChrome, Namespaces, PageChrome, RepoState};
use crate::webui::PreEscaped;
use crate::webui::render_flash;
use crate::webui::repo_link;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::User;
use gitquarry_core::backup::replica_mark;
use gitquarry_core::storage::entities::RepoConfig;
use maud::{Html, html};

/// Whether `section` is one of the two that list mirrors and the bucket is a
/// backup's replica, where none of them syncs on its own
/// (`gitquarry_core::backup::replica_mark`).
///
/// # Errors
///
/// The replica mark can't be read.
pub(crate) async fn mirrors_on_replica(ctx: &AppContext, section: &str) -> anyhow::Result<bool> {
    match section {
        "settings_mirrors" | "settings_publish" => replica_mark::is_replica_cached(ctx.backend().as_ref()).await,
        _ => Ok(false),
    }
}

/// The sections whose page opens to whoever is there, for the sidebar to link
/// no other. Only a hint: `handler_repo` decides again on every one.
#[derive(Debug, Clone, Copy)]
pub(crate) enum OpenSections {
    /// To an admin, or the holder of a bootstrap grant.
    Every,
    Only(&'static [&'static str]),
}

impl OpenSections {
    /// What `me` may open of the repo at `config`, once they were let in.
    ///
    /// # Errors
    ///
    /// Their role on the repo can't be read.
    pub(crate) async fn to(
        ctx: &AppContext,
        me: Option<&User>,
        repo_name: &str,
        config: &RepoConfig,
    ) -> anyhow::Result<Self> {
        let Some(me) = me.filter(|me| !me.is_admin) else {
            return Ok(Self::Every);
        };
        let backend = ctx.backend();
        let is_owner =
            access::can_manage_repo_members_for(backend.as_ref(), &ctx.cipher, &me.username, repo_name).await?;
        Ok(Self::Only(match (is_owner, hidden_by_deletion(config, Some(me))) {
            (true, true) => &["settings_danger_zone"],
            (true, false) => &["settings_reviewers", "settings_webhooks", "settings_danger_zone"],
            (false, true) => &[],
            (false, false) => &["settings_reviewers", "settings_webhooks"],
        }))
    }

    fn has(self, section: &str) -> bool {
        match self {
            Self::Every => true,
            Self::Only(open) => open.contains(&section),
        }
    }
}

/// Which of [`settings_sections`]' ids owns a given `RepoConfForm::action` —
/// [`handler_repo_conf_post`](super::handler_repo_conf_post) uses this to know which single section to
/// re-render after a save, same job `RepoConfForm`'s own doc comment
/// describes for `action` itself, just inverted (action → owning page
/// instead of page → accepted actions). Falls back to `"settings"` (general)
/// for `""`/anything unrecognized, matching [`render_settings_section`]'s own
/// fallback arm.
pub(super) fn section_for_action(action: &str) -> &'static str {
    match action {
        "set_default_branch" => "settings_default_branch",
        "set_protected_branches" => "settings_protected_branches",
        "set_protected_tags" => "settings_protected_tags",
        "set_require_signed_commits" => "settings_signed_commits",
        "set_topics" => "settings_topics",
        "set_required_reviewers" | "set_close_issues_on" => "settings_reviewers",
        "set_labels" => "settings_labels",
        "set_workflow_states" => "settings_workflow",
        "set_issue_priorities" | "set_issue_kinds" => "settings_issue_fields",
        "set_lfs_max_blob_size" => "settings_lfs",
        "set_perm" => "settings_permissions",
        "add_mirror"
        | "edit_mirror"
        | "delete_mirror"
        | "sync_mirror_now"
        | "approve_deletions"
        | "discard_deletions"
        | "restore_deletion"
        | "preview_deletions"
        | "view_mirror_diff"
        | "preview_mirror_force"
        | "apply_mirror_force"
        | "restore_mirror_force"
        | "restore_release_trash"
        | "purge_release_trash" => "settings_mirrors",
        "add_publish_mirror"
        | "edit_publish_mirror"
        | "delete_publish_mirror"
        | "preview_publish_mirror"
        | "publish_mirror_now" => "settings_publish",
        "add_webhook" | "edit_webhook" | "rotate_webhook_secret" | "delete_webhook" | "redeliver_webhook" => {
            "settings_webhooks"
        }
        "move_repo" => "settings_move",
        "delete_repo" | "restore_repo" | "purge_repo" => "settings_danger_zone",
        _ => "settings",
    }
}

/// Section ids/hrefs/labels for [`render_settings_section`]'s own sidebar —
/// same "id, href, label" shape [`crate::webui::account_sections`] uses for the
/// account settings sidebar (this one's `.settings-sidebar`/
/// `.settings-layout` too — same CSS, a second instance). Used to render as
/// `project_subnav`'s horizontal tab row instead, which read fine for
/// account settings' 6 entries but wrapped badly (or forced `table.tabs`'s
/// own horizontal scroll) at this page's 17.
/// `"settings"`, not `"settings_general"`: it's also `header_bar`'s
/// top-level "Settings" tab target, so a bare `?view=settings` link (the
/// tab itself, [`handler_repo_conf_post`](super::handler_repo_conf_post)'s `restore_repo` redirect) lands
/// on a real section instead of a dead end that'd need its own
/// default-redirect.
fn settings_sections(repo_name: &str, locale: gitquarry_i18n::Locale) -> [(&'static str, String, String); 17] {
    use gitquarry_i18n::web::repo_settings as t;
    let link = |view: &str| repo_link(repo_name, view, "").to_string();
    [
        ("settings", link("settings"), t::repo_conf_heading(locale)),
        (
            "settings_default_branch",
            link("settings_default_branch"),
            t::default_branch_heading(locale),
        ),
        (
            "settings_protected_branches",
            link("settings_protected_branches"),
            t::protected_branches_heading(locale),
        ),
        (
            "settings_protected_tags",
            link("settings_protected_tags"),
            t::protected_tags_heading(locale),
        ),
        (
            "settings_signed_commits",
            link("settings_signed_commits"),
            t::require_signed_commits_heading(locale),
        ),
        ("settings_topics", link("settings_topics"), t::topics_heading(locale)),
        (
            "settings_reviewers",
            link("settings_reviewers"),
            t::required_reviewers_heading(locale),
        ),
        ("settings_labels", link("settings_labels"), t::labels_heading(locale)),
        (
            "settings_workflow",
            link("settings_workflow"),
            t::workflow_heading(locale),
        ),
        (
            "settings_issue_fields",
            link("settings_issue_fields"),
            t::issue_fields_heading(locale),
        ),
        ("settings_lfs", link("settings_lfs"), t::lfs_limit_heading(locale)),
        (
            "settings_permissions",
            link("settings_permissions"),
            t::permissions_heading(locale),
        ),
        ("settings_mirrors", link("settings_mirrors"), t::mirrors_heading(locale)),
        (
            "settings_publish",
            link("settings_publish"),
            gitquarry_i18n::web::publish_mirrors::heading(locale),
        ),
        (
            "settings_webhooks",
            link("settings_webhooks"),
            gitquarry_i18n::web::webhooks::heading(locale),
        ),
        ("settings_move", link("settings_move"), t::move_repo_heading(locale)),
        (
            "settings_danger_zone",
            link("settings_danger_zone"),
            t::delete_repo_label(locale),
        ),
    ]
}

/// `section` is one of [`settings_sections`]'s ids — everything else this
/// page's data (`?view=`-dispatched on the GET side, [`section_for_action`]
/// -dispatched after a POST) is still fetched unconditionally by both
/// callers, same as before this split, when one call here rendered all 13
/// sections at once: splitting *what's shown* from *what's fetched* would
/// trade a bigger diff across both call sites for a per-tab fetch saving
/// neither caller asked for. Only the assembly changed — a sidebar row per
/// [`settings_sections`] entry plus exactly one sub-form's markup instead
/// of all 13 stacked.
///
/// The whole thing (sidebar, flash, and the one active section) is wrapped
/// in `#repo-settings-body` — every sub-form under `repo_settings/` other
/// than the mirrors/permissions sections (which have their own narrower
/// `#mirrors-section`/`#perm-grid` targets) is `data-async
/// data-async-target="#repo-settings-body"`, so a save re-renders in
/// place instead of leaving the browser's "confirm resubmission" dialog
/// for a later F5.
pub(crate) fn render_settings_section(
    section: &str,
    repo_name: &str,
    config: &RepoConfig,
    current_owner: &str,
    namespaces: Namespaces<'_>,
    state: RepoState<'_>,
    chrome: PageChrome<'_>,
) -> Html {
    let Namespaces { move_targets } = namespaces;
    let RepoState {
        manifest,
        granted,
        reviewers_without_grant,
        mirrors,
        unfinished_mirror_deletions,
        mr_links,
        deletion_records,
        forced_records,
        release_links,
        release_trash,
        publish_mirrors,
        on_replica,
        webhooks: webhooks_list,
        webhook_deliveries,
    } = state;
    let PageChrome {
        csrf,
        message,
        publish_preview,
        mirror_diff,
        mirror_force,
        mirror_delete,
        webhook_secret,
        confirm,
        may_purge,
        open,
        retry,
        locale,
    } = chrome;
    let forms = FormChrome { csrf, confirm, locale };
    // Scopes `retry` (only ever the one action that just failed, if any)
    // down to the single sub-form it actually belongs to — every other
    // sub-form gets `None` and falls back to its own stored value, same as
    // a plain page load.
    let retry_for = |action: &str| retry.filter(|f| f.action == action);
    let sections = settings_sections(repo_name, locale);
    // Normalized once, up front, rather than matched separately by the
    // sub-nav below and the `content` dispatch further down: an
    // unrecognized `section` (a stale bookmark, a typo'd `?view=`) falls
    // back to general content either way (`content`'s own `_` arm), so the
    // sub-nav needs the same fallback id to highlight the tab that actually
    // matches what's showing — highlighting nothing while general's content
    // renders anyway would be its own small "which tab am I on" bug.
    let active = sections
        .iter()
        .find(|(id, _, _)| *id == section)
        .map_or("settings", |(id, _, _)| id);
    let content = match active {
        "settings_default_branch" => super::default_branch::render_default_branch_form(
            repo_name,
            config.archived,
            manifest,
            csrf,
            retry_for("set_default_branch"),
            locale,
        ),
        "settings_protected_branches" => super::protected_branches::render_protected_branches_form(
            repo_name,
            config,
            manifest,
            csrf,
            retry_for("set_protected_branches"),
            locale,
        ),
        "settings_protected_tags" => super::protected_tags::render_protected_tags_form(
            repo_name,
            config,
            manifest,
            csrf,
            retry_for("set_protected_tags"),
            locale,
        ),
        "settings_signed_commits" => super::require_signed_commits::render_require_signed_commits_form(
            repo_name,
            config,
            manifest,
            csrf,
            retry_for("set_require_signed_commits"),
            locale,
        ),
        "settings_topics" => {
            super::topics::render_topics_form(repo_name, config, csrf, retry_for("set_topics"), locale)
        }
        "settings_reviewers" => html! {
            (super::required_reviewers::render_required_reviewers_form(
                repo_name,
                config,
                reviewers_without_grant,
                csrf,
                retry_for("set_required_reviewers"),
                locale,
            ))
            (super::close_issues::render_close_issues_form(repo_name, config, csrf, retry_for("set_close_issues_on"), locale))
        },
        "settings_labels" => {
            super::labels::render_labels_form(repo_name, config, csrf, retry_for("set_labels"), locale)
        }
        "settings_workflow" => {
            super::workflow::render_workflow_form(repo_name, config, csrf, retry_for("set_workflow_states"), locale)
        }
        "settings_issue_fields" => {
            super::issue_fields::render_issue_fields_form(repo_name, config, csrf, retry, locale)
        }
        "settings_lfs" => {
            super::lfs_limit::render_lfs_limit_form(repo_name, config, csrf, retry_for("set_lfs_max_blob_size"), locale)
        }
        "settings_permissions" => crate::webui::settings_section(
            &gitquarry_i18n::web::repo_settings::permissions_heading(locale),
            None,
            html! {
                (crate::webui::repo::components::unreadable_notice(
                    granted.unreadable,
                    gitquarry_i18n::web::repo_settings::unreadable_grants_warning,
                    locale,
                ))
                (super::permissions::render_perm_grid(
                    repo_name,
                    &granted.items,
                    csrf,
                    confirm,
                    retry_for("set_perm"),
                    locale,
                ))
            },
        ),
        "settings_mirrors" => html! {
            @if let Some(shown) = mirror_force {
                (super::mirror_force::render_panel(repo_name, shown, retry_for("apply_mirror_force"), forms))
            }
            @if let Some(shown) = mirror_diff {
                (super::mirror_diff::render_panel(repo_name, shown, config.archived, csrf, locale))
            }
            (super::mirrors::render_mirrors_section(
                repo_name,
                mirrors,
                unfinished_mirror_deletions,
                super::mirrors::MirrorRows {
                    archived: config.archived,
                    mr_links,
                    deletion_records,
                    forced_records,
                    release_links,
                },
                mirror_delete,
                retry,
                forms,
            ))
            (super::release_trash::render_release_trash(repo_name, release_trash, config.archived, csrf, locale))
        },
        "settings_publish" => super::publish_mirrors::render_publish_mirrors_section(
            repo_name,
            publish_mirrors,
            config.archived,
            publish_preview,
            retry,
            forms,
        ),
        "settings_webhooks" => super::webhooks::render_webhooks_section(
            repo_name,
            webhooks_list,
            webhook_deliveries,
            webhook_secret,
            retry,
            forms,
        ),
        "settings_move" => {
            super::move_repo::render_move_repo_form(repo_name, move_targets, retry_for("move_repo"), forms)
        }
        "settings_danger_zone" => super::danger_zone::render_delete_repo_form(
            repo_name,
            config.deleted_at,
            may_purge,
            retry_for("delete_repo"),
            retry_for("purge_repo"),
            forms,
        ),
        // "settings" (general) falls in here too, alongside any unrecognized
        // `?view=` value — same "unknown view, show the first tab" fallback
        // every other repo view already has via `handler_repo`'s own
        // `view.get("view").map_or("about", ...)`.
        _ => super::general::render_repo_conf_form(repo_name, config, current_owner, retry_for(""), forms),
    };
    html! {
      div id="repo-settings-body" {
        // Vertical sidebar instead of `project_subnav`'s horizontal tab
        // row — same `.settings-layout`/`.settings-sidebar`/
        // `.settings-content` `account_settings_page` already uses for its
        // own 6-section nav, reused as-is rather than a new look: 14
        // sections is too many for one horizontal row on anything but a
        // wide viewport without either wrapping badly or forcing
        // `table.tabs`'s own horizontal scroll just to reach "delete repo".
        div class="settings-layout" {
            nav class="settings-sidebar" aria-label=(gitquarry_i18n::web::chrome::repo_settings_sidebar_nav_label(locale)) {
                ul {
                    @for (id, href, label) in sections.iter().filter(|(id, _, _)| open.has(id)) {
                        li {
                            a class=[(active == *id).then_some("active")] aria-current=[(active == *id).then_some("page")] href=(href) { (label) }
                        }
                    }
                }
            }
            div class="settings-content" {
                (PreEscaped(render_flash(message, locale)))
                @if on_replica {
                    div class="flash flash-warn" role="status" {
                        (gitquarry_i18n::web::repo_settings::mirrors_on_replica(locale))
                    }
                }
                (content)
            }
        }
      }
    }
}
