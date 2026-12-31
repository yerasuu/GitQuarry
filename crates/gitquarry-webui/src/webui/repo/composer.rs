//! The Markdown textarea the issue and merge request forms share, marked up
//! for `composer.js`.

use gitquarry_i18n::Locale;
#[cfg(feature = "tracker")]
use gitquarry_i18n::web::repo::issues as t;
use maud::{Html, html};

/// The textarea, submitted as `name`, with the hooks `composer.js` upgrades.
/// Without that script it stays a plain field. `id` must be unique on the
/// page: the script derives its own element ids from it and keys the draft on
/// it. The form around it needs the `csrf` field and, for an accessible name, a
/// `label` for `id`.
///
/// The HTML parser drops a newline right after the start tag, so one is
/// written ahead of `content` for it to drop instead of one of `content`'s.
pub(crate) fn composer_textarea(id: &str, name: &str, repo_name: &str, content: &str) -> Html {
    textarea(id, name, repo_name, content, false)
}

/// [`composer_textarea`], empty, for a form that asks before it discards what
/// was typed and so keeps no draft of it.
#[cfg(feature = "tracker")]
pub(crate) fn composer_textarea_without_draft(id: &str, name: &str, repo_name: &str) -> Html {
    textarea(id, name, repo_name, "", true)
}

fn textarea(id: &str, name: &str, repo_name: &str, content: &str, no_draft: bool) -> Html {
    html! {
        textarea name=(name) id=(id) rows="4" cols="60" data-composer="" data-no-draft[no_draft] data-repo=(repo_name)
            data-preview-url="/_markdown/preview" data-issues-suggest-url="/_issues/suggest"
            data-users-suggest-url="/_users/suggest" { "\n" (content) }
    }
}

/// The `<script>` for [`composer_textarea`]s; once per page. Empty without the
/// `tracker` feature, which is what serves the preview and the suggestions.
pub(crate) fn composer_script(locale: Locale) -> Html {
    #[cfg(feature = "tracker")]
    {
        html! { script src=(crate::webui::composer_js_url()) data-labels=(labels(locale)) defer {} }
    }
    #[cfg(not(feature = "tracker"))]
    {
        let _ = locale;
        html! {}
    }
}

/// What `composer.js` calls its controls, as the JSON it reads.
#[cfg(feature = "tracker")]
fn labels(locale: Locale) -> String {
    serde_json::json!({
        "write": t::composer_write(locale),
        "preview": t::composer_preview(locale),
        "split": t::composer_split(locale),
        "fullscreen": t::composer_fullscreen(locale),
        "empty": t::composer_preview_empty(locale),
        "loading": t::composer_preview_loading(locale),
        "failed": t::composer_preview_failed(locale),
        "suggestions": t::composer_suggestions(locale),
        "draft-saved": t::composer_draft_saved(locale),
        "draft-restored": t::composer_draft_restored(locale),
        "draft-older": t::composer_draft_older(locale),
        "draft-failed": t::composer_draft_failed(locale),
        "draft-signed-out": t::composer_draft_signed_out(locale),
        "draft-restore": t::composer_draft_restore(locale),
        "draft-discard": t::composer_draft_discard(locale),
        "toolbar": t::composer_toolbar(locale),
        "h1": t::composer_heading(locale, 1),
        "h2": t::composer_heading(locale, 2),
        "h3": t::composer_heading(locale, 3),
        "bold": t::composer_bold(locale),
        "italic": t::composer_italic(locale),
        "strike": t::composer_strike(locale),
        "code": t::composer_code(locale),
        "link": t::composer_link(locale),
        "image": t::composer_image(locale),
        "list": t::composer_list(locale),
        "numbered": t::composer_numbered(locale),
        "task": t::composer_task(locale),
        "quote": t::composer_quote(locale),
        "codeblock": t::composer_codeblock(locale),
        "language": t::composer_language(locale),
        "no-language": t::composer_no_language(locale),
        "table": t::composer_table(locale),
        "details": t::composer_details(locale),
        "sample-text": t::composer_sample_text(locale),
        "sample-code": t::composer_sample_code(locale),
        "sample-column": t::composer_sample_column(locale),
        "sample-summary": t::composer_sample_summary(locale),
        "sample-details": t::composer_sample_details(locale),
    })
    .to_string()
}
