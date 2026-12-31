//! `/_assets/*`: the stylesheet, scripts and icon baked into the binary, and
//! the content-hashed URLs pages link them by.

use super::page_chrome;
use axum::Router;
use axum::response::Response;
use axum::routing::get;

/// Content baked in at compile time via `include_str!`, so its hash is
/// stable for the lifetime of the process — a strong `ETag` computed once
/// lets `static_asset_response` answer with `304 Not Modified` on every
/// repeat visit instead of re-sending the file, without needing a
/// content-hashed URL to stay cache-safe across deploys.
fn asset_etag(content: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let digest = Sha256::digest(content.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2 + 2);
    hex.push('"');
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex.push('"');
    hex
}

/// Shared response shape for every static asset: honors `If-None-Match`
/// with a `304` (skipping the body entirely), otherwise serves the file with
/// a year-long `Cache-Control` — safe because a change to the file changes
/// its `ETag`, so a stale cache never serves stale content, it just costs
/// one conditional round-trip to notice.
///
/// `immutable` drops even that round-trip, and is only correct for an asset
/// whose *URL* carries its content hash (every asset below has one —
/// [`style_css_url`]/[`app_js_url`]/[`styler_js_url`]/[`hljs_js_url`]/
/// [`hljs_line_numbers_js_url`] — this used to be true only of the
/// stylesheet, which is why a plain fixed `/_assets/app.js`-style path once
/// needed `immutable: false` here; a script tag pinned to whatever build a
/// browser first saw is exactly the bug a hashed URL exists to avoid, once
/// one is in place there's no reason to still pay the round-trip).
/// [`favicon.svg`](handler_favicon_svg) is the one exception: its `<link
/// rel="icon">` has no query-string convention browsers respect the same
/// way, so it stays a fixed path, `immutable: false`.
fn static_asset_response(
    req_headers: &axum::http::HeaderMap,
    content_type: &'static str,
    content: &'static str,
    etag: &str,
    immutable: bool,
) -> Response {
    use axum::response::IntoResponse;
    if req_headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        == Some(etag)
    {
        return (
            axum::http::StatusCode::NOT_MODIFIED,
            [(axum::http::header::ETAG, etag.to_string())],
        )
            .into_response();
    }
    (
        [
            (axum::http::header::CONTENT_TYPE, content_type.to_string()),
            (axum::http::header::ETAG, etag.to_string()),
            (
                axum::http::header::CACHE_CONTROL,
                if immutable {
                    "public, max-age=31536000, immutable".to_string()
                } else {
                    "public, max-age=31536000".to_string()
                },
            ),
        ],
        content,
    )
        .into_response()
}

/// A route's fixed path plus its own content hash in the query string, so
/// one static route can still be served `immutable` (see
/// [`static_asset_response`]'s own doc comment): a changed asset is a
/// changed URL, so a repeat visit needs no conditional request at all,
/// unlike a fixed path that only shortens the round trip to a `304`.
/// Shared by every asset's own `_url()` function below — each just picks
/// its own path and content.
fn versioned_asset_url(path: &str, content: &str) -> String {
    let etag = asset_etag(content);
    let hash = etag.trim_matches('"');
    format!("{path}?v={}", &hash[..16])
}

/// `GET /_assets/style.css` — every page's stylesheet ([`page_chrome::STYLE`]),
/// served as a file rather than inlined into each response.
pub(super) async fn handler_style_css(headers: axum::http::HeaderMap) -> Response {
    static ETAG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| asset_etag(page_chrome::STYLE));
    static_asset_response(&headers, "text/css; charset=utf-8", page_chrome::STYLE, &ETAG, true)
}

/// The `<link href>` for [`handler_style_css`] — see [`versioned_asset_url`].
pub(crate) fn style_css_url() -> &'static str {
    static URL: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| versioned_asset_url("/_assets/style.css", page_chrome::STYLE));
    &URL
}

/// `GET /_assets/favicon.svg` — the tab icon, the same mark
/// [`page_chrome::BRAND_MARK_PATH`] draws in the topbar, wrapped in a
/// standalone SVG document. Built here rather than vendored as its own
/// file so the mark has one definition; served as a file like every other
/// asset, since `img-src 'self'` (see [`security_headers`](super::security_headers)) is what a
/// `<link rel="icon">` is checked against.
///
/// The fill is a literal colour, not `currentColor` and not the accent
/// custom property: nothing about the page's stylesheet reaches an icon the
/// browser paints in its own chrome. `--accent-dark-500` rather than the
/// light theme's `#8b0000`, because a tab strip is as often dark as light
/// and the lighter red is the one that stays legible on both.
pub(super) async fn handler_favicon_svg(headers: axum::http::HeaderMap) -> Response {
    static CONTENT: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\"><path fill=\"#e0574f\" d=\"{}\"/></svg>",
            page_chrome::BRAND_MARK_PATH
        )
    });
    static ETAG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| asset_etag(&CONTENT));
    static_asset_response(&headers, "image/svg+xml", &CONTENT, &ETAG, false)
}

/// `GET /_assets/app.js` — this project's own hand-written client JS (see
/// `style/app.js`'s own doc comment). Served as an actual same-origin file,
/// not inlined into `<head>` the way `STYLE` is: `script-src 'self'` (see
/// [`security_headers`](super::security_headers)) allows a same-origin *file*, not inline `<script>`
/// text, so unlike CSS this can't just be spliced into every page.
async fn handler_app_js(headers: axum::http::HeaderMap) -> Response {
    static ETAG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| asset_etag(APP_JS));
    static_asset_response(&headers, "text/javascript; charset=utf-8", APP_JS, &ETAG, true)
}
const APP_JS: &str = include_str!("style/app.js");

/// The `<script src>` for [`handler_app_js`] — see [`versioned_asset_url`].
pub(crate) fn app_js_url() -> &'static str {
    static URL: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| versioned_asset_url("/_assets/app.js", APP_JS));
    &URL
}

/// `GET /_assets/styler.js` — the pinned `styler` build vendored alongside
/// `style/vendor/styler.css` (see [`page_chrome::STYLE`]'s doc comment for
/// the tag/re-vendor story). Same serving shape as [`handler_app_js`]; a
/// second same-origin script file needs no CSP change, `script-src 'self'`
/// already covers it.
async fn handler_styler_js(headers: axum::http::HeaderMap) -> Response {
    static ETAG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| asset_etag(STYLER_JS));
    static_asset_response(&headers, "text/javascript; charset=utf-8", STYLER_JS, &ETAG, true)
}
const STYLER_JS: &str = include_str!("style/vendor/styler.js");

/// The `<script src>` for [`handler_styler_js`] — see [`versioned_asset_url`].
pub(crate) fn styler_js_url() -> &'static str {
    static URL: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| versioned_asset_url("/_assets/styler.js", STYLER_JS));
    &URL
}

/// `GET /_assets/board.js` — drag and drop for the board, its own file so only
/// the board page loads it (see that file's own comment).
async fn handler_board_js(headers: axum::http::HeaderMap) -> Response {
    static ETAG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| asset_etag(BOARD_JS));
    static_asset_response(&headers, "text/javascript; charset=utf-8", BOARD_JS, &ETAG, true)
}
const BOARD_JS: &str = include_str!("style/board.js");

/// The `<script src>` for [`handler_board_js`] — see [`versioned_asset_url`].
#[cfg(feature = "tracker")]
pub(crate) fn board_js_url() -> &'static str {
    static URL: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| versioned_asset_url("/_assets/board.js", BOARD_JS));
    &URL
}

/// `GET /_assets/composer.js` — the Markdown editor over the
/// issue forms' textareas (see that file's own comment); only those pages
/// load it.
async fn handler_composer_js(headers: axum::http::HeaderMap) -> Response {
    static ETAG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| asset_etag(COMPOSER_JS));
    static_asset_response(&headers, "text/javascript; charset=utf-8", COMPOSER_JS, &ETAG, true)
}
const COMPOSER_JS: &str = include_str!("style/composer.js");

/// The `<script src>` for [`handler_composer_js`] — see [`versioned_asset_url`].
#[cfg(feature = "tracker")]
pub(crate) fn composer_js_url() -> &'static str {
    static URL: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| versioned_asset_url("/_assets/composer.js", COMPOSER_JS));
    &URL
}

/// `GET /_assets/issue.js` — saving without reload, keyboard shortcuts and
/// autocomplete on the issue pages; only those load it.
async fn handler_issue_js(headers: axum::http::HeaderMap) -> Response {
    static ETAG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| asset_etag(ISSUE_JS));
    static_asset_response(&headers, "text/javascript; charset=utf-8", ISSUE_JS, &ETAG, true)
}
const ISSUE_JS: &str = include_str!("style/issue.js");

/// The `<script src>` for [`handler_issue_js`] — see [`versioned_asset_url`].
pub(crate) fn issue_js_url() -> &'static str {
    static URL: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| versioned_asset_url("/_assets/issue.js", ISSUE_JS));
    &URL
}

/// `GET /_assets/task-dialog.js` — the "new task" dialog of the board and the
/// issue list.
async fn handler_task_dialog_js(headers: axum::http::HeaderMap) -> Response {
    static ETAG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| asset_etag(TASK_DIALOG_JS));
    static_asset_response(&headers, "text/javascript; charset=utf-8", TASK_DIALOG_JS, &ETAG, true)
}
const TASK_DIALOG_JS: &str = include_str!("style/task-dialog.js");

/// The `<script src>` for [`handler_task_dialog_js`] — see [`versioned_asset_url`].
#[cfg(feature = "tracker")]
pub(crate) fn task_dialog_js_url() -> &'static str {
    static URL: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| versioned_asset_url("/_assets/task-dialog.js", TASK_DIALOG_JS));
    &URL
}

/// `GET /_assets/passkey.js` — the WebAuthn ceremonies (see that file's own
/// comment). Its own file rather than part of `app.js` because only the
/// pages with a passkey control load it.
async fn handler_passkey_js(headers: axum::http::HeaderMap) -> Response {
    static ETAG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| asset_etag(PASSKEY_JS));
    static_asset_response(&headers, "text/javascript; charset=utf-8", PASSKEY_JS, &ETAG, true)
}
const PASSKEY_JS: &str = include_str!("style/passkey.js");

/// The `<script src>` for [`handler_passkey_js`] — see [`versioned_asset_url`].
pub(crate) fn passkey_js_url() -> &'static str {
    static URL: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| versioned_asset_url("/_assets/passkey.js", PASSKEY_JS));
    &URL
}

/// `GET /_assets/pat.js` — what the token form does besides working as plain
/// HTML (see that file's own comment); only that page loads it.
async fn handler_pat_js(headers: axum::http::HeaderMap) -> Response {
    static ETAG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| asset_etag(PAT_JS));
    static_asset_response(&headers, "text/javascript; charset=utf-8", PAT_JS, &ETAG, true)
}
const PAT_JS: &str = include_str!("style/pat.js");

/// The `<script src>` for [`handler_pat_js`] — see [`versioned_asset_url`].
pub(crate) fn pat_js_url() -> &'static str {
    static URL: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| versioned_asset_url("/_assets/pat.js", PAT_JS));
    &URL
}

/// `GET /_assets/hljs.js` — `highlight.js`, vendored the same way
/// [`handler_styler_js`] is (`scripts/vendor-hljs.sh` re-runs the fetch on a
/// version bump). Client-side syntax highlighting for the blob view and
/// every diff view — see `repo::blob::render_blob`'s and
/// `repo::components::color_diff`'s own doc comments for how each feeds it
/// `<code class="language-*">` fragments.
async fn handler_hljs_js(headers: axum::http::HeaderMap) -> Response {
    static ETAG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| asset_etag(HLJS_JS));
    static_asset_response(&headers, "text/javascript; charset=utf-8", HLJS_JS, &ETAG, true)
}
const HLJS_JS: &str = include_str!("style/vendor/hljs.js");

/// The `<script src>` for [`handler_hljs_js`] — see [`versioned_asset_url`].
pub(crate) fn hljs_js_url() -> &'static str {
    static URL: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| versioned_asset_url("/_assets/hljs.js", HLJS_JS));
    &URL
}

/// `GET /_assets/hljs-line-numbers.js` — the official `highlight.js`
/// companion plugin that turns the blob view's single tokenized block into
/// numbered, individually anchorable rows (`app.js`'s own doc comment on
/// where it's invoked) — the piece that lets `#L42` permalinks survive
/// highlighting a whole file as one unit instead of losing per-line
/// anchors the way tokenizing line-by-line would (splitting a multi-line
/// comment/string across separate highlight calls loses its own state).
async fn handler_hljs_line_numbers_js(headers: axum::http::HeaderMap) -> Response {
    static ETAG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| asset_etag(HLJS_LINE_NUMBERS_JS));
    static_asset_response(
        &headers,
        "text/javascript; charset=utf-8",
        HLJS_LINE_NUMBERS_JS,
        &ETAG,
        true,
    )
}
const HLJS_LINE_NUMBERS_JS: &str = include_str!("style/vendor/hljs-line-numbers.js");

/// The `<script src>` for [`handler_hljs_line_numbers_js`] — see
/// [`versioned_asset_url`].
pub(crate) fn hljs_line_numbers_js_url() -> &'static str {
    static URL: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| versioned_asset_url("/_assets/hljs-line-numbers.js", HLJS_LINE_NUMBERS_JS));
    &URL
}

/// `/_assets/*` alone: the stylesheet, scripts and icon every page's chrome
/// ([`layout`](super::layout)) links. Stateless, so any router can mount it — the one
/// outside [`router`](super::router) being `gitquarry-server`'s setup wizard, a separate
/// short-lived server whose page uses the same chrome.
pub fn asset_routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/_assets/style.css", get(handler_style_css))
        .route("/_assets/app.js", get(handler_app_js))
        .route("/_assets/favicon.svg", get(handler_favicon_svg))
        .route("/_assets/styler.js", get(handler_styler_js))
        .route("/_assets/passkey.js", get(handler_passkey_js))
        .route("/_assets/pat.js", get(handler_pat_js))
        .route("/_assets/board.js", get(handler_board_js))
        .route("/_assets/composer.js", get(handler_composer_js))
        .route("/_assets/issue.js", get(handler_issue_js))
        .route("/_assets/task-dialog.js", get(handler_task_dialog_js))
        .route("/_assets/hljs.js", get(handler_hljs_js))
        .route("/_assets/hljs-line-numbers.js", get(handler_hljs_line_numbers_js))
}
