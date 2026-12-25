//! `header_bar`/`admin_header` (title bar plus tabs) and breadcrumbs, with the feature gates that decide which tabs exist.

use super::tabs::{TitleOwner, active_tab_label, tabs_bar, title_bar};
use crate::webui::raw_link::raw_link;
use crate::webui::repo_link::repo_link;
use gitquarry_core::auth::access;

/// Same two-bar treatment [`header_bar`] gives repo pages (red-underlined
/// title, then a gray tabs bar right below it) — for the admin pages that
/// aren't about a repo (`/_settings`, `/_users`). Without the tabs bar these
/// looked like a different, unfinished site: just a heading bolted onto the
/// topnav with nothing marking where chrome ends and content starts. `active`
/// is `"settings"` or `"users"`, same active-tab convention as [`header_bar`].
/// `federation`: [`federation_ui_active`]'s own result — the "peers" tab is
/// dropped entirely when `[federation]` isn't configured, rather than shown
/// as a tab that only ever leads to a 503.
pub(crate) fn admin_header(active: &str, federation: bool, locale: gitquarry_i18n::Locale) -> String {
    use gitquarry_i18n::web::chrome;
    let mut tabs: Vec<(&str, String, String)> = vec![
        (
            "settings",
            "/_settings/footer".to_string(),
            chrome::settings_tab(locale),
        ),
        ("users", "/_users".to_string(), chrome::users_tab(locale)),
        ("groups", "/_groups".to_string(), chrome::groups_tab(locale)),
    ];
    if federation {
        tabs.push(("peers", "/_peers".to_string(), chrome::peers_tab(locale)));
    }
    tabs.push(("audit", "/_audit".to_string(), chrome::audit_tab(locale)));
    let tabs = &tabs[..];
    maud::html! {
        (title_bar(active_tab_label(tabs, active), None, None, None, None, maud::html! {}))
        (tabs_bar(tabs, active, &maud::html! {}, &chrome::page_tabs_nav_label(locale), &chrome::page_tabs_toggle_label(locale)))
    }
    .into_string()
}

/// Bundles [`header_bar`]'s less-central params — same reasoning as
/// [`crate::auth::web::groups::PageChrome`] (not in scope here, see that struct's
/// own doc comment): adding `locale` as an 8th positional arg would trip
/// clippy's `too_many_arguments`.
pub(crate) struct HeaderExtras<'a> {
    /// The repo's free-text public name (`RepoConfig::display_name`) — shown
    /// as the page heading in place of the raw slug when set. `None` for a
    /// repo not yet backfilled (`domain::repo::backfill_slug`) or predating
    /// the field, in which case [`header_bar`] falls back to `bare_name`.
    pub(crate) display_name: Option<&'a str>,
    pub(crate) description: Option<&'a str>,
    pub(crate) archived: bool,
    pub(crate) visibility: gitquarry_core::storage::entities::Visibility,
    /// Branch names for the cgit-style ref switcher next to the title —
    /// empty for views with no meaningful "current branch" to switch away
    /// from (settings, the error-retry paths, an empty repo). Names only
    /// (not [`gitquarry_core::git::browse::RefInfo`]): the switcher just
    /// needs something to link, not a sha/subject/date per branch.
    pub(crate) branches: &'a [String],
    pub(crate) menu_extra: &'a str,
    /// Pre-rendered markup slotted between the title and the tabs — empty
    /// for every view except the ones that actually have something to put
    /// there (the summary view's language bar in `airy` density, mockup-
    /// positioned above the tabs rather than in the sidebar). Kept as an
    /// explicit per-call opt-in instead of always-present chrome so views
    /// that don't set it don't pay for computing whatever it would've shown.
    pub(crate) below_header: &'a str,
    /// Pre-rendered markup slotted *after* the main tabs bar — a sub-nav
    /// row, not the summary language bar `below_header` above is for (that
    /// one sits between the title and the tabs on purpose, mockup-
    /// positioned; a sub-nav reads backwards up there, it has to follow the
    /// tab it belongs to). Same "empty for every view but the ones that
    /// need it" opt-in as `below_header`.
    pub(crate) sub_tabs: &'a str,
    /// [`tracker_ui_active`]'s own result — whether the tabs bar gets a
    /// single "issues" tab-group slot (issues/merges/board/milestones behind
    /// [`project_subnav`]) or merge requests get the top-level slot back to
    /// themselves. Passed in rather than computed here: this module has no
    /// `AppContext` of its own, and every caller already has one.
    pub(crate) tracker_active: bool,
    /// [`owner_is_linkable`]'s result for this viewer.
    pub(crate) owner_linked: bool,
    pub(crate) locale: gitquarry_i18n::Locale,
}

/// Whether the title of `repo_name`'s pages may link its namespace: not for a
/// group the viewer can't see ([`access::can_see_group`]), whose page answers
/// them as a name nobody has. A failed lookup leaves the name unlinked.
pub(crate) async fn owner_is_linkable(
    ctx: &gitquarry_core::app::AppContext,
    headers: &axum::http::HeaderMap,
    repo_name: &str,
) -> bool {
    let Some((namespace, _)) = repo_name.rsplit_once('/') else {
        return false;
    };
    let Ok(chain) = access::ancestor_group_chain(ctx.backend().as_ref(), &ctx.cipher, namespace).await else {
        return false;
    };
    // A namespace with no group of that name is a user's.
    if chain.last().is_none_or(|group| group.name != namespace) {
        return true;
    }
    let viewer = crate::auth::web::login::current_user(ctx, headers).await;
    access::can_see_group(viewer.as_ref(), &chain)
}

/// `true` only when `[federation]` is configured for this deploy
/// (`ctx.federation` is `Some`). Federation is an optional, separately
/// deployed binary: without it every `/_peers` and `/_account/tokens`
/// request just answers 503 (`federation_proxy`'s own
/// `federation_unavailable()`), so the chrome that links them
/// ([`admin_header`]'s peers tab, [`account_sections`]'s tokens entry) is
/// dropped instead of left pointing at a dead end.
pub(crate) fn federation_ui_active(ctx: &gitquarry_core::app::AppContext) -> bool {
    ctx.federation.is_some()
}

/// `true` only when both the `tracker` cargo feature is compiled in *and*
/// `[tracker]` is actually configured for this deploy (`ctx.tracker` is
/// `Some`) — either alone isn't enough: a `tracker`-feature build with no
/// `[tracker]` section has none of the rendering code's dependencies
/// missing, but every issues/board/milestones call would just 503
/// (`tracker_unavailable`); a non-`tracker` build has no rendering code for
/// those views at all regardless of what `ctx.tracker` says. Drives whether
/// the tabs bar and its sub-nav offer the full issues/board/milestones
/// group or fall back to a standalone "pull requests" tab (pull requests
/// themselves need no tracker at all — `gitquarry-core`'s own
/// `domain::pull_request`) — same degrade `feature = "tracker"` being off
/// entirely already caused before this, now also triggered by the tracker
/// process simply being unconfigured or unreachable at runtime.
pub(crate) fn tracker_ui_active(ctx: &gitquarry_core::app::AppContext) -> bool {
    cfg!(feature = "tracker") && ctx.tracker.is_some()
}

/// Title bar + tabs, cgit-style: repo name on top, tabs below (active tab
/// highlighted), small non-tab links (atom feed) off to the side.
pub(crate) fn header_bar(repo_name: &str, rev: &str, active: &str, extras: HeaderExtras<'_>) -> String {
    let title = repo_title_bar(repo_name, rev, active, &extras);
    let HeaderExtras {
        menu_extra,
        below_header,
        sub_tabs,
        tracker_active,
        locale,
        ..
    } = extras;
    use gitquarry_i18n::web::chrome;
    let mut tab_defs: Vec<(&str, String)> = vec![
        ("about", chrome::about_tab(locale)),
        ("summary", chrome::summary_tab(locale)),
        ("refs", chrome::refs_tab(locale)),
        ("log", chrome::log_tab(locale)),
        ("tree", chrome::tree_tab(locale)),
        ("stats", chrome::stats_tab(locale)),
        ("releases", chrome::releases_tab(locale)),
    ];
    // One tab, not three ("issues"/"merges"/"board" used to each get their
    // own): all three (plus milestones, which never had one) are the same
    // "project management" concern wearing different views, not distinct
    // top-level sections -- `project_subnav` below is where the actual
    // issues/merges/board/milestones choice lives now. Only when
    // `tracker_active` (`tracker_ui_active`'s own doc comment) — inactive,
    // merge requests get this slot back to themselves instead of
    // disappearing behind a group whose other three entries would all 503.
    if tracker_active {
        tab_defs.push(("issues", chrome::tracker_tab(locale)));
    } else {
        tab_defs.push(("merges", chrome::merges_tab(locale)));
    }
    tab_defs.push(("settings", chrome::settings_tab(locale)));
    let tabs: Vec<(&str, String, String)> = tab_defs
        .iter()
        .map(|(view, label)| {
            let rev_for_link = if matches!(*view, "settings" | "releases" | "issues" | "merges") {
                ""
            } else {
                rev
            };
            (
                *view,
                repo_link(repo_name, view, rev_for_link).to_string(),
                label.clone(),
            )
        })
        .collect();
    let menu_extra = maud::PreEscaped(menu_extra.to_string());
    let below_header = maud::PreEscaped(below_header.to_string());
    let sub_tabs = maud::PreEscaped(sub_tabs.to_string());
    maud::html! {
        (title)
        (below_header)
        (tabs_bar(&tabs, active, &menu_extra, &chrome::page_tabs_nav_label(locale), &chrome::page_tabs_toggle_label(locale)))
        (sub_tabs)
    }
    .into_string()
}

/// The part of [`header_bar`] that shows the repo's own config (name,
/// visibility, archived, description), apart so that an async save of it can
/// replace the `#title-bar` of the page it was sent from.
pub(crate) fn repo_title_bar(repo_name: &str, rev: &str, active: &str, extras: &HeaderExtras<'_>) -> maud::Markup {
    let &HeaderExtras {
        display_name,
        description,
        archived,
        visibility,
        branches,
        owner_linked,
        locale,
        ..
    } = extras;
    use gitquarry_core::storage::entities::Visibility;
    use gitquarry_i18n::web::chrome;
    let atom_link = raw_link("atom", repo_name, "").to_string();

    // Settings and the other views exempt from `can_view_repo` still render
    // this header, so it is the second place that marks a page `noindex`.
    if visibility == Visibility::Unlisted {
        crate::webui::robots::mark_unlisted();
    }
    let badge = match visibility {
        Visibility::Private => Some(
            maud::html! { span class="badge" { (crate::webui::icons::lock()) " " (chrome::private_visibility_badge(locale)) } },
        ),
        Visibility::Limited => Some(
            maud::html! { span class="badge" { (crate::webui::icons::lock()) " " (chrome::limited_visibility_badge(locale)) } },
        ),
        Visibility::Unlisted => Some(
            maud::html! { span class="badge" { (crate::webui::icons::eye()) " " (chrome::unlisted_visibility_badge(locale)) } },
        ),
        Visibility::Public => None,
    };
    let sub = maud::html! {
        @if archived {
            tr { td class="sub" colspan="2" { span class="badge" { (crate::webui::icons::archive()) " " (chrome::archived_notice(locale)) } " " (chrome::archived_notice_detail(locale)) } }
        }
        @if let Some(desc) = description && !desc.is_empty() {
            tr { td class="sub" colspan="2" { (desc) } }
        }
    };
    // cgit-style: the current branch is a switcher, not plain text — shown
    // only when there's actually a rev and more than the one branch to
    // switch to (a single-branch repo has nothing to switch between).
    let ref_switcher = (!rev.is_empty() && !branches.is_empty()).then(|| {
        maud::html! {
            details class="dropdown ref-switch" {
                summary { (crate::webui::icons::branch()) " " (rev) }
                div class="dropdown-menu" {
                    @for name in branches {
                        a class=[(name == rev).then_some("active")] href=(repo_link(repo_name, active, name).to_string()) { (name) }
                    }
                }
            }
        }
    });
    // `repo_name` is always `<namespace>/<repo>` (see `title_bar`'s own doc
    // comment on `owner`) — split once rather than plumbing a second,
    // separately-resolved owner string through just for this.
    let (owner_slug, bare_name) = repo_name.rsplit_once('/').unwrap_or(("", repo_name));
    let owner = (!owner_slug.is_empty()).then_some(TitleOwner {
        slug: owner_slug,
        linked: owner_linked,
    });
    let title = display_name.unwrap_or(bare_name);
    title_bar(title, owner, badge, Some(&atom_link), ref_switcher, sub)
}

/// `display_name`: the repo's `RepoConfig::display_name`, rendered as the
/// first crumb in place of the slug the crumb's own href still uses — same
/// split [`header_bar`] makes for the title above it.
///
/// `leaf_view`: view to use for the link of the last segment (the actual
/// file/folder being shown) — "tree" while navigating folders, "blob" while
/// viewing a file. Intermediate segments are always folders.
pub(crate) fn breadcrumbs(
    repo_name: &str,
    display_name: Option<&str>,
    rev: &str,
    path: &str,
    leaf_view: &str,
    locale: gitquarry_i18n::Locale,
) -> String {
    use gitquarry_i18n::web::chrome;
    let segments: Vec<&str> = if path.is_empty() {
        Vec::new()
    } else {
        path.split('/').collect()
    };
    let last = segments.len().saturating_sub(1);
    let mut acc = String::new();
    let crumbs: Vec<(String, &str)> = segments
        .into_iter()
        .enumerate()
        .map(|(i, seg)| {
            if i > 0 {
                acc.push('/');
            }
            acc.push_str(seg);
            let view = if i == last { leaf_view } else { "tree" };
            (repo_link(repo_name, view, rev).path(&acc).to_string(), seg)
        })
        .collect();
    // `<nav><ol>`, not `<p><span>`: a screen reader's landmark-jump and
    // list-navigation commands both need real semantics here, not a
    // paragraph of inline spans that happens to look like a path.
    maud::html! {
        nav aria-label=(chrome::breadcrumb_nav_label(locale)) {
            ol class="breadcrumb" {
                li class="breadcrumb-item" {
                    a href=(repo_link(repo_name, "tree", rev).to_string()) { (crate::webui::repo_label(repo_name, display_name)) }
                }
                @for (i, (href, seg)) in crumbs.iter().enumerate() {
                    li class="breadcrumb-sep" aria-hidden="true" { "/" }
                    @if i == last {
                        li class="breadcrumb-item current" aria-current="page" { (seg) }
                    } @else {
                        li class="breadcrumb-item" { a href=(href) { (seg) } }
                    }
                }
            }
        }
    }
    .into_string()
}
