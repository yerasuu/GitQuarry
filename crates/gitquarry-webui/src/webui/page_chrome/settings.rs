//! Account-settings page shell and the card/field helpers settings pages are built from.

/// Section ids/hrefs/labels for [`account_settings_page`]'s sidebar —
/// `"profile"`/`"appearance"`/`"security"`/`"keys"`/`"favorites"`/`"pat"`/
/// `"tokens"`, each a top-level `/_account/<id>` route (no username in the
/// URL: unlike the public [`crate::auth::web::profile`] page, every one of
/// these only ever operates on the logged-in session's own account, resolved
/// server-side — there's nothing here a URL segment could usefully name).
/// `federation`: [`federation_ui_active`]'s own result — `"tokens"` is
/// federation's fine-grained token page (proxied to `gitquarry-federation`,
/// see `webui::federation_proxy`), so it's left out entirely on a deploy
/// with no `[federation]` section instead of listed as a section that only
/// ever answers 503.
fn account_sections(federation: bool, locale: gitquarry_i18n::Locale) -> Vec<(&'static str, &'static str, String)> {
    use gitquarry_i18n::web::chrome;
    let mut sections = vec![
        ("profile", "/_account/profile", chrome::account_profile_section(locale)),
        (
            "appearance",
            "/_account/appearance",
            chrome::account_appearance_section(locale),
        ),
        ("security", "/_account/security", chrome::security_tab(locale)),
        ("keys", "/_account/keys", chrome::keys_tab(locale)),
        ("favorites", "/_account/favorites", chrome::favorites_tab(locale)),
        ("pat", "/_account/pat", chrome::pat_tab(locale)),
    ];
    if federation {
        sections.push(("tokens", "/_account/tokens", chrome::tokens_tab(locale)));
    }
    sections
}

/// GitHub-style settings panel: a left sidebar naming every section
/// ([`account_sections`]), the given section's own content to its right —
/// replaces the old shared-tab-bar-with-the-public-profile-page treatment
/// ([`admin_header`]'s sibling this used to be) now that these pages have
/// their own `/_account/*` url space instead of living under
/// `/_profile/<user>/*`. `content` is each page's own body markup; this is
/// the whole page body (sidebar + content together), not a `header` slot
/// like [`admin_header`]/[`header_bar`] return — the two-column flex layout
/// needs both sides in one unbroken markup tree, not a `header`/`body`
/// string pair [`layout`] concatenates without knowing about the grid
/// between them.
pub(crate) fn account_settings_page(
    active: &str,
    content: maud::Html,
    federation: bool,
    locale: gitquarry_i18n::Locale,
) -> maud::Html {
    use gitquarry_i18n::web::chrome;
    let sections = account_sections(federation, locale);
    // The page's own `h2` comes from the same tuple the sidebar entry does,
    // so the two can never drift apart and no page needs a second copy of
    // its own title as a separate message. Without it every account page
    // opened straight into an `h3`/`h4` with no heading above it, leaving
    // the section unnamed for anyone not reading the sidebar's active row.
    let title = sections
        .iter()
        .find(|(id, _, _)| *id == active)
        .map(|(_, _, label)| label.clone())
        .unwrap_or_default();
    maud::html! {
        div class="settings-layout" {
            nav class="settings-sidebar" aria-label=(chrome::settings_sidebar_nav_label(locale)) {
                ul {
                    @for (id, href, label) in &sections {
                        li {
                            a class=[(active == *id).then_some("active")] aria-current=[(active == *id).then_some("page")] href=(href) { (label) }
                        }
                    }
                }
            }
            div class="settings-content" {
                h2 class="settings-title" { (title) }
                (content)
            }
        }
    }
}

/// One settings block: a card with its own `h3`, optional explanatory
/// prose, and whatever form/table `body` is. Every `/_account/*` page (and
/// the admin `/_settings`) is a stack of these rather than a flat run of
/// `h4` + bare `<form>` — a long page like `security` was otherwise a wall
/// of controls with nothing marking where one concern ended and the next
/// began.
///
/// `heading` is an `h3` because [`account_settings_page`] already owns the
/// page's `h2`: the old pages started at `h4` with nothing above them,
/// skipping two levels for anyone navigating by headings.
pub(crate) fn settings_section(heading: &str, prose: Option<&str>, body: maud::Html) -> maud::Html {
    maud::html! {
        section class="card card-pad settings-section" {
            h3 { (heading) }
            @if let Some(prose) = prose {
                p class="muted" { (prose) }
            }
            (body)
        }
    }
}

/// One labelled control: `label` above it, hint below when there is one.
/// The `div.field` markup predates this (`/_settings`, the MR forms) but
/// had no CSS rule at all, so it rendered as a bare block and every account
/// page skipped labels entirely in favour of placeholders — which vanish on
/// first keystroke, aren't announced as labels, and give no click target.
pub(crate) fn field(id: Option<&str>, label: &str, hint: Option<&str>, control: maud::Html) -> maud::Html {
    maud::html! {
        div class="field" {
            @match id {
                Some(id) => label for=(id) { (label) },
                None => span class="field-label" { (label) },
            }
            (control)
            @if let Some(hint) = hint {
                span class="hint" { (hint) }
            }
        }
    }
}
