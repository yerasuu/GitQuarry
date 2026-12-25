//! The body textarea every issue form shares, marked up for `composer.js`.

use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use maud::{Markup, html};

/// Upper bound on what `POST /_markdown/preview` renders. Far above any
/// real issue body; it exists so the preview can't be used to make the
/// server parse arbitrarily large input.
pub(crate) const MAX_PREVIEW_BYTES: usize = 64 * 1024;

/// The `name="body"` textarea with the hooks `composer.js` upgrades. Without
/// that script it stays the plain field it always was. `id` must be unique
/// on the page: the script derives its own element ids from it.
///
/// The HTML parser drops a newline right after the start tag, so one is
/// written ahead of `content` for it to drop instead of one of `content`'s.
pub(crate) fn composer_textarea(id: &str, repo_name: &str, content: &str, locale: Locale) -> Markup {
    html! {
        textarea name="body" id=(id) rows="4" cols="60" data-composer="" data-repo=(repo_name)
            data-preview-url="/_markdown/preview" data-issues-suggest-url="/_issues/suggest"
            data-users-suggest-url="/_users/suggest" data-label-suggestions=(t::composer_suggestions(locale))
            data-label-write=(t::composer_write(locale)) data-label-preview=(t::composer_preview(locale))
            data-label-bold=(t::composer_bold(locale)) data-label-italic=(t::composer_italic(locale))
            data-label-code=(t::composer_code(locale)) data-label-link=(t::composer_link(locale))
            data-label-list=(t::composer_list(locale)) data-label-quote=(t::composer_quote(locale))
            data-label-empty=(t::composer_preview_empty(locale))
            data-label-loading=(t::composer_preview_loading(locale))
            data-label-failed=(t::composer_preview_failed(locale)) { "\n" (content) }
    }
}

/// The `<script>` for [`composer_textarea`]s; once per page, after the last.
pub(crate) fn composer_script() -> Markup {
    html! { script src=(crate::webui::composer_js_url()) defer {} }
}
