//! The outer `<html>` layout, its stylesheet and brand/footer constants.

use axum::http::HeaderMap;
use gitquarry_core::app::AppContext;

/// One `:root`-scoped block of CSS custom-property declarations per theme —
/// `style/{light,dark}.css`, each just the variable list, no
/// selector wrapper — plus the base pieces (`page-shell.css` to `footer.css`), the actual component styles, which
/// only ever reference `var(--x)` and so never need to change when a theme
/// is added. Adding a third theme later (a user-chosen accent, a
/// high-contrast mode, ...) is one more `.css` file plus one more
/// `[data-theme='...']` block below, not a rewrite of this constant or of
/// the base pieces (`page-shell.css` to `footer.css`).
///
/// `dense.css`/`airy.css` are a second, independent axis (spacing/font-size/
/// radius/line-height/letter-spacing — see [`crate::webui::density_pref`]), not a
/// color scheme, so it composes more simply than theme: `dense.css` is just
/// part of the plain `:root` defaults (no `prefers-*` media query exists for
/// density), and `airy.css` only needs the one explicit-override block.
///
/// `mobile.css` is a third axis (screen size, not user-chosen like the two
/// above — see its own doc comment) — full rules under its own
/// `@media (max-width: 640px)`, not bare custom-property declarations like
/// the theme/density files, so it needs no wrapper here and just goes last:
/// after the base pieces (`page-shell.css` to `footer.css`), so equal-specificity ties between the two resolve in
/// its favor regardless of whichever theme/density is also active.
///
/// Composed with `concat!`/`include_str!` (both compile-time), not a runtime
/// `format!`: `STYLE` stays a plain `&'static str`, no allocation on every
/// response for what's static content.
///
/// Default (no explicit pick) still follows `prefers-color-scheme`;
/// [`layout`]'s `<html data-theme>` — set from the `theme` cookie
/// ([`crate::webui::theme_pref::handler_toggle_theme`]) or the account default
/// ([`crate::webui::theme_pref::effective_theme`]) — overrides that in either
/// direction, no client script needed: `[data-theme=dark]` forces dark even
/// in a light OS, and `:not([data-theme=light])` inside the media query
/// keeps the OS's dark mode from winning once someone's explicitly picked
/// light.
///
/// `style/vendor/styler.css` — a pinned build of the shared `styler`
/// framework (`ssh://localhost-git:2222/yerasuu/styler`, tag `v0.2.0`;
/// re-vendor with that repo's own `scripts/vendor.sh` after a tag bump, no
/// Cargo-native pin exists for a non-crate asset) — goes *first*, so every
/// rule below it wins any same-specificity collision by source order alone
/// (e.g. this file's own `.btn`/`table.list` over styler's `.btn`/`table`):
/// existing pages stay pixel-identical, while everything styler has that
/// this file doesn't (toast, modal, accordion, ...) becomes available for
/// later, page-by-page adoption. `light.css`/`dark.css` alias a handful of
/// styler's own token names (`--text`, `--ok`, `--warn`, ...) to values
/// already defined here, so those components render in this exact
/// palette instead of styler's own default one.
///
/// `style/vendor/hljs-light.css`/`hljs-dark.css` — `highlight.js`'s own
/// vendored theme (`scripts/vendor-hljs.sh`), placed after the base pieces (`page-shell.css` to `footer.css`) since
/// it's real selectors rather than variables (see the include site below
/// for why that means no wrapper block here, unlike `light.css`/`dark.css`).
///
/// Served as its own `/_assets/style.css` (see
/// `webui::handler_style_css`), not spliced into `<head>`: at ~150KB it was
/// 96% of every HTML response, re-sent on every navigation and re-brotli'd
/// per request — measured at +21ms on a page that otherwise rendered in
/// 1.8ms. As a file it compresses once, caches for a year against its own
/// `ETag`, and lets the CSP drop `style-src 'unsafe-inline'`.
pub(crate) const STYLE: &str = concat!(
    include_str!("../style/vendor/styler.css"),
    ":root {\n",
    include_str!("../style/light.css"),
    include_str!("../style/dense.css"),
    "}\n",
    "@media (prefers-color-scheme: dark) {\n",
    "  :root:not([data-theme='light']) {\n",
    include_str!("../style/dark.css"),
    "  }\n",
    "}\n",
    ":root[data-theme='dark'] {\n",
    include_str!("../style/dark.css"),
    "}\n",
    ":root[data-density='airy'] {\n",
    include_str!("../style/airy.css"),
    "}\n",
    include_str!("../style/page-shell.css"),
    include_str!("../style/header-tabs.css"),
    include_str!("../style/layout.css"),
    include_str!("../style/sidebar.css"),
    include_str!("../style/repo-index.css"),
    include_str!("../style/menus.css"),
    include_str!("../style/blob-diff.css"),
    include_str!("../style/badges-avatars.css"),
    include_str!("../style/readme.css"),
    include_str!("../style/forms.css"),
    include_str!("../style/footer.css"),
    include_str!("../style/refresh.css"),
    include_str!("../style/sections.css"),
    include_str!("../style/issue-sidebar.css"),
    include_str!("../style/issue-list.css"),
    include_str!("../style/board.css"),
    include_str!("../style/task-dialog.css"),
    // `highlight.js`'s vendored theme — real selectors, not custom
    // properties, so unlike `light.css`/`dark.css` above each file governs
    // its own light/dark guarding internally (see `hljs-light.css`/
    // `hljs-dark.css`'s own header comments) instead of needing a wrapper
    // here. Light first, unguarded default; dark after it, both its guard
    // conditions strictly more specific so it wins when either applies
    // regardless of source order.
    include_str!("../style/vendor/hljs-light.css"),
    include_str!("../style/vendor/hljs-dark.css"),
    include_str!("../style/mobile.css"),
    // Last: the per-render utility classes (widths, language colours,
    // `display:inline`) a view picks by name instead of writing a `style`
    // attribute the CSP would have to allow. See the file's own header.
    include_str!("../style/utilities.css"),
);

/// General cgit/kernel.org-style layout: sans-serif, dense tables with thin
/// borders, dark red accent, monospace only in code/diff blocks.
///
/// `topnav_auth`: pre-rendered login-state snippet (from
/// [`crate::auth::web::login::topnav`]), already HTML — empty string when OIDC
/// isn't configured at all, matching this page's look from before login
/// existed.
///
/// `theme`: [`crate::webui::theme_pref::effective_theme`]'s result —
/// `"dark"`/`"light"`/`""`, written straight onto `<html data-theme>` so
/// [`STYLE`]'s CSS picks it up before first paint (no flash of the wrong
/// theme waiting on JS that doesn't exist here anyway).
///
/// `density`: [`crate::webui::density_pref::effective_density`]'s result —
/// `"dense"`/`"airy"`/`""` — same mechanism, a second independent axis (see
/// [`STYLE`]'s doc comment).
///
/// `data-accent="crimson"` is static, not a preference — always on, no
/// cookie/account default/toggle — it's this project's identity (matches
/// the mockup's brand red, and the red `--accent` already in
/// `light.css`/`dark.css`), not a per-viewer pick the way theme/density
/// are. Briefly `"teal"`: this preset's `--accent-500` sits close to
/// `vendor/styler.css`'s own `--danger-500`, which once made the active
/// nav tab and a form-validation error read as near-identical reds — but
/// `light.css`/`dark.css`'s own `--danger` stays deliberately un-aliased
/// to `--accent` (see their own comments), so the two are still visually
/// distinct where it matters most (that alias is what actually caused the
/// original collision, not this preset choice alone).
/// Who the copyright line names, and from when. Constants rather than a
/// setting: this is the project's own notice, not something a deploy
/// customises — a fork changes it here, in the same commit it changes the
/// name everywhere else.
/// The quarry-block mark, as one `<path d>`: the topbar's brand link draws
/// it inline (filled by CSS, so it follows the accent), and
/// `webui::handler_favicon_svg` wraps this same string in a standalone SVG
/// document for the tab icon. One copy — a redrawn logo can't end up
/// matching in the header and stale in the tab.
pub(crate) const BRAND_MARK_PATH: &str = "M12 1.5 2 7v10l10 5.5L22 17V7L12 1.5Zm0 2.3 7.6 4.18L12 12.1 4.4 7.98 12 3.8Zm-8 5.86 7.2 3.95v7.7L4 17.2V9.66Zm9.2 11.65v-7.7L20.4 9.66v7.54l-7.2 4.11Z";

const COPYRIGHT_HOLDER: &str = "Yerasuu";
const COPYRIGHT_YEAR: &str = "2026";

/// The footer's "source" link (`ServerSettings::source_link`, already
/// resolved to an href — see [`resolve_source_link_href`]) — a
/// process-wide `OnceLock`, not a `layout` parameter: `layout` renders on
/// every single page (~35 call sites across the crate), and this one link
/// changes only when an admin edits `/_settings` and the process restarts
/// to apply it (same "restart to apply" contract every other `ServerSettings`
/// field already has), so it isn't worth threading a new argument through
/// every one of them. `gitquarry-server`'s `serve::run` calls
/// [`init_source_link`] once at startup, right after resolving
/// `ServerSettings`; unset (tests, or before that runs) reads as "no link".
static SOURCE_LINK: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Called once at startup with the already-resolved href — see
/// [`resolve_source_link_href`]. A second call (there shouldn't be one) is
/// silently ignored rather than panicking: a `OnceLock` staying at whatever
/// value it first got is a safer failure mode for page chrome than crashing
/// the server over it.
pub fn init_source_link(href: Option<String>) {
    let _ = SOURCE_LINK.set(href);
}

/// `ServerSettings::source_link`'s raw stored value (either an absolute
/// `http(s)://` URL or a `namespace/name` repo path) resolved to what
/// actually belongs in `href=`. Pulled out of [`init_source_link`]'s call
/// site so it's independently testable without a real `OnceLock` write.
pub fn resolve_source_link_href(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with("http://") || raw.starts_with("https://") {
        Some(raw.to_string())
    } else {
        Some(format!("/{raw}"))
    }
}

/// The document of a page served although the UI is off: the footer's source
/// link and nothing else of [`layout`]'s chrome, whose every link leads to a
/// route that isn't there. A source kept in a repo here has no page either, so
/// it is named and not linked: it is still there to clone. The assets it does
/// link are in `webui::license_routes`.
pub(crate) fn layout_without_ui(title: &str, body: &str, locale: gitquarry_i18n::Locale) -> String {
    maud::html! {
        (maud::DOCTYPE)
        html lang=(locale.code()) data-accent="crimson" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) " - GitQuarry" }
                link rel="icon" type="image/svg+xml" href="/_assets/favicon.svg";
                link rel="stylesheet" href=(crate::webui::style_css_url());
            }
            body {
                main id="content" { (crate::webui::PreEscaped(body)) }
                footer class="site-footer" {
                    span { (gitquarry_i18n::web::chrome::footer_copyright(locale, COPYRIGHT_YEAR, COPYRIGHT_HOLDER)) }
                    @if let Some(link) = SOURCE_LINK.get().and_then(|v| v.as_deref()) {
                        " · "
                        @match link.strip_prefix('/') {
                            Some(repo) => { (gitquarry_i18n::web::chrome::source_nav(locale)) ": " code { (repo) } }
                            None => { a href=(link) { (gitquarry_i18n::web::chrome::source_nav(locale)) } }
                        }
                    }
                    " · GitQuarry " (env!("CARGO_PKG_VERSION"))
                }
            }
        }
    }
    .into_string()
}

/// [`layout`] in the theme and density the viewer behind `headers` chose.
pub(crate) async fn layout_for_viewer(
    ctx: &AppContext,
    headers: &HeaderMap,
    title: &str,
    header: &str,
    body: &str,
    topnav_auth: &str,
    locale: gitquarry_i18n::Locale,
) -> String {
    let theme = crate::webui::effective_theme(ctx, headers).await;
    let density = crate::webui::effective_density(ctx, headers).await;
    layout(title, header, body, topnav_auth, theme, density, locale)
}

pub fn layout(
    title: &str,
    header: &str,
    body: &str,
    topnav_auth: &str,
    theme: &str,
    density: &str,
    locale: gitquarry_i18n::Locale,
) -> String {
    use gitquarry_i18n::web::chrome;
    let csrf = crate::webui::csrf::current_csrf_field();
    maud::html! {
        (maud::DOCTYPE)
        html lang=(locale.code())
            data-theme=[(!theme.is_empty()).then_some(theme)]
            data-density=[(!density.is_empty()).then_some(density)]
            data-accent="crimson" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                @if crate::webui::robots::is_unlisted() {
                    meta name="robots" content=(crate::webui::robots::NOINDEX);
                }
                title { (title) " - GitQuarry" }
                link rel="icon" type="image/svg+xml" href="/_assets/favicon.svg";
                link rel="stylesheet" href=(crate::webui::style_css_url());
                script src=(crate::webui::styler_js_url()) defer {}
                // Both before `app.js`: it calls into `window.hljs` (see its
                // own doc comment) once the DOM is parsed, which `defer`
                // guarantees happens after these two have already run.
                script src=(crate::webui::hljs_js_url()) defer {}
                script src=(crate::webui::hljs_line_numbers_js_url()) defer {}
                script src=(crate::webui::app_js_url()) defer {}
            }
            body data-error-generic=(chrome::async_request_failed(locale)) {
                a class="skip-link" href="#content" { (chrome::skip_to_content(locale)) }
                div id="topbar" {
                    div class="inner" {
                        span class="brand" {
                            a href="/" {
                                svg viewBox="0 0 24 24" aria-hidden="true" {
                                    path d=(BRAND_MARK_PATH) {}
                                }
                                "GitQuarry"
                            }
                        }
                        // Pure-CSS collapse (no JS in this codebase at all):
                        // a hidden checkbox + its `<label>` as the visible
                        // hamburger toggle, `nav` shown via the sibling
                        // `:checked ~ nav` selector below the base pieces'
                        // existing 640px breakpoint — full-width `nav` stays
                        // as-is above it.
                        input type="checkbox" id="nav-toggle" class="nav-toggle-input";
                        label for="nav-toggle" class="nav-toggle-btn" aria-label=(chrome::menu_toggle_label(locale)) { (crate::webui::icons::menu()) }
                        nav {
                            a href="/" { (chrome::repos_nav(locale)) }
                            a href="/_new" { (chrome::new_repo_nav(locale)) }
                            a href="/_groups" { (chrome::groups_tab(locale)) }
                            (crate::webui::PreEscaped(topnav_auth))
                            span class="nav-prefs" {
                                (crate::webui::theme_pref::render_theme_toggle(theme, &csrf))
                                (crate::webui::density_pref::render_density_toggle(density, &csrf))
                            }
                        }
                    }
                }
                main id="content" tabindex="-1" {
                    // A message parked by `flash::redirect` on the response
                    // before this one. Rendered here rather than by each
                    // handler so a mutation only has to redirect somewhere
                    // sensible to have its outcome shown.
                    (crate::webui::PreEscaped(crate::webui::flash::render_current(locale)))
                    (crate::webui::PreEscaped(header))
                    (crate::webui::PreEscaped(body))
                }
                // Outside `main`, so "skip to content" lands on the page's
                // own content and a screen reader reaching the end of it
                // isn't handed the same three links on every page.
                footer class="site-footer" {
                    span { (chrome::footer_copyright(locale, COPYRIGHT_YEAR, COPYRIGHT_HOLDER)) }
                    @if let Some(link) = SOURCE_LINK.get().and_then(|v| v.as_deref()) {
                        " · "
                        a href=(link) { (chrome::source_nav(locale)) }
                    }
                    " · "
                    a href="/_license" rel="license" { "AGPL-3.0-or-later" }
                    " · "
                    a href="/_changelog" { (chrome::changelog_nav(locale)) " " (env!("CARGO_PKG_VERSION")) }
                }
            }
        }
    }
    .into_string()
}
