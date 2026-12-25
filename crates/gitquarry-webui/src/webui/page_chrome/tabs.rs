//! The tabs bar, project sub-nav and title bar every repo/admin page stacks under the topnav.

#[cfg(feature = "tracker")]
use crate::webui::repo_link::repo_link;

/// The tab links themselves — the familiar ` | `-separated inline row above
/// `mobile.css`'s breakpoint, a plain stacked vertical list below it
/// (`.tabs-list a` forces `display: block`) either way. Shared by
/// [`tabs_bar`], [`project_subnav`], and `issues`/`merges`'s own status
/// filter — duplicating this list/separator markup risked one copy
/// drifting (a missing `aria-hidden`) in a way a shared helper can't.
///
/// `toggle`, when `Some((id, label))`, additionally wraps a hamburger
/// checkbox/label around the list so it starts *collapsed* on mobile,
/// `:checked` revealing it — worth the extra tap only for a row with
/// enough entries that showing them all plainly would otherwise eat a lot
/// of vertical space (the main tabs bar's 9). [`project_subnav`]'s 4 and
/// the status filter's 3 already read fine as a short always-visible
/// stack, so both pass `None`: a toggle there would hide content that
/// "collapsing" was never actually saving room on.
///
/// `id` must be unique *on the page* when given: more than one of these
/// can render together (the issues/merge-request list shows the main tabs
/// bar and its own status filter at once), and `:checked ~` needs each row's own
/// checkbox/list pair matched unambiguously — not shared with a sibling
/// row's.
pub(crate) fn tab_links(toggle: Option<(&str, &str)>, tabs: &[(&str, String, String)], active: &str) -> maud::Html {
    maud::html! {
        @if let Some((id, label)) = toggle {
            input type="checkbox" id=(id) class="tabs-toggle-input";
            label for=(id) class="tabs-toggle-btn" aria-label=(label) { (crate::webui::icons::menu()) }
        }
        span class="tabs-list" {
            @for (i, (tab_id, href, label)) in tabs.iter().enumerate() {
                @if i > 0 {
                    // `aria-hidden`, own element (not a bare text node): a
                    // vertical mobile list hides these via CSS, which only
                    // works on something with its own box to hide — a raw
                    // `" | "` text node has none.
                    span class="tab-sep" aria-hidden="true" { " | " }
                }
                a class=[(active == *tab_id).then_some("active")] aria-current=[(active == *tab_id).then_some("page")] href=(href) { (label) }
            }
        }
    }
}

/// The tabs bar itself — the row [`header_bar`] and [`admin_header`] both
/// need below their title bar. `tabs` is `(id-to-match-against-active,
/// href, label)`; pulled out so the two callers can't drift into slightly
/// different markup for what's meant to be the same tabs-bar chrome.
/// `right`: pre-rendered HTML (star/text-size buttons, currently only
/// [`header_bar`] uses this) for a right-aligned cell in the same row —
/// empty skips the cell entirely rather than rendering an empty one.
pub(super) fn tabs_bar(
    tabs: &[(&str, String, String)],
    active: &str,
    right: &str,
    nav_label: &str,
    toggle_label: &str,
) -> maud::Html {
    maud::html! {
        table class="tabs" role="navigation" aria-label=(nav_label) {
            tr {
                td { (tab_links(Some(("tabs-toggle", toggle_label)), tabs, active)) }
                @if !right.is_empty() {
                    td class="tabs-right" { (crate::webui::PreEscaped(right)) }
                }
            }
        }
    }
}

/// The "issues" top-level tab's own sub-nav — issues/merge requests/board/
/// milestones live one level down from the tab bar now (see `tab_defs`'s
/// own comment on why those collapsed into one tab), rendered via
/// `header_bar`'s `sub_tabs` slot. None of the four are `rev`-scoped (same
/// reasoning `tab_defs` already applies to `issues`/`releases`/`settings`),
/// so unlike the primary tabs bar this one never threads `rev` through at
/// all. Not a [`tabs_bar`] call: that always emits a bare `table.tabs`, and
/// this needs the extra `.subnav` modifier (see its own CSS doc comment).
/// No hamburger toggle (`tab_links`'s own `toggle: None`) — only 4 entries,
/// already reads fine as a short always-visible stack on mobile. Only
/// called when `tracker` is on (`docs/tracker-binary-split-concept.md`) — its
/// sole caller in `repo/mod.rs` is gated the same way.
#[cfg(feature = "tracker")]
pub(crate) fn project_subnav(repo_name: &str, active_sub: &str, locale: gitquarry_i18n::Locale) -> maud::Html {
    use gitquarry_i18n::web::chrome;
    let tabs: Vec<(&str, String, String)> = [
        ("issues", chrome::issues_tab(locale)),
        ("merges", chrome::merges_tab(locale)),
        ("board", chrome::board_tab(locale)),
        ("milestones", chrome::milestones_tab(locale)),
    ]
    .into_iter()
    .map(|(view, label)| (view, repo_link(repo_name, view, "").to_string(), label))
    .collect();
    maud::html! {
        table class="tabs subnav" role="navigation" aria-label=(chrome::project_subnav_label(locale)) {
            tr {
                td { (tab_links(None, &tabs, active_sub)) }
            }
        }
    }
}

/// Looks up the display label for whichever `id` is currently `active` —
/// used for the "GitQuarry / {label}" title so the breadcrumb shows
/// translated text instead of the (deliberately untranslated, English-only)
/// tab id.
pub(super) fn active_tab_label<'a>(tabs: &'a [(&str, String, String)], active: &'a str) -> &'a str {
    tabs.iter()
        .find(|(id, _, _)| *id == active)
        .map(|(_, _, label)| label.as_str())
        .unwrap_or(active)
}

/// A repo's namespace as [`title_bar`] shows it.
pub(super) struct TitleOwner<'a> {
    pub(super) slug: &'a str,
    pub(super) linked: bool,
}

/// The red-underlined "GitQuarry / {title}" title table, shared by
/// [`header_bar`] and [`admin_header`] — `atom_link` and `sub_rows` are the
/// only two things that differ between a repo page and an admin page.
/// `owner`: the repo's namespace slug (user or group, whichever it is —
/// `/_profile/<slug>` already resolves either), linked when
/// [`TitleOwner::linked`], in place of the
/// site-brand home link `header_bar` used to put there — the standalone
/// "owner: ..." row this replaced is gone, not moved elsewhere. `None` for
/// [`admin_header`] (not a repo page — nothing to link there), which keeps
/// the old "GitQuarry / <label>" home-link behavior unchanged.
///
/// `ref_switcher`: pre-rendered cgit-style branch dropdown, right-aligned
/// next to the title — replaces the old plain "@ <rev>" sub-row with
/// something that also lets a viewer switch branches from wherever they
/// are, not just from the refs tab. `None` for the same non-repo pages
/// `owner` is `None` for, and for a repo page with nothing to switch
/// between (see [`header_bar`]'s own `ref_switcher` construction).
pub(super) fn title_bar(
    title: &str,
    owner: Option<TitleOwner<'_>>,
    badge: Option<maud::Html>,
    atom_link: Option<&str>,
    ref_switcher: Option<maud::Html>,
    sub_rows: maud::Html,
) -> maud::Html {
    maud::html! {
        // `role="presentation"`: `h1` above already carries the real
        // heading semantics, so this table is pure visual layout — without
        // the override, screen readers would additionally announce it as a
        // 1-row data table on top of the heading.
        table id="title-bar" class="header" role="presentation" {
            tr {
                td class="main" {
                    h1 {
                        @if let Some(TitleOwner { slug, linked: true }) = owner {
                            // `/_profile/{username}` is one segment; a slash means a subgroup, whose page is `/_group/<path>`.
                            @let section = if slug.contains('/') { "_group" } else { "_profile" };
                            a href=(format!("/{section}/{}", crate::webui::escaping::url_encode(slug))) { (slug) }
                        } @else if let Some(owner) = owner {
                            (owner.slug)
                        } @else {
                            a href="/" { "GitQuarry" }
                        }
                        " / " (title)
                    }
                    @if let Some(b) = badge { (b) }
                }
                @if let Some(r) = ref_switcher {
                    td class="ref-switch-cell" { (r) }
                }
                @if let Some(l) = atom_link {
                    td class="atom" { a href=(l) { "atom" } }
                }
            }
            (sub_rows)
        }
    }
}
