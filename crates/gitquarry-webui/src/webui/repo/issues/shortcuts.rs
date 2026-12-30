//! The keyboard-shortcut help panel and the script of the issue pages,
//! `style/issue.js`, which finds its targets by `data-shortcut`. The script
//! holds no URLs and no text: the links, labels and key names all come from
//! the markup, and without JavaScript the panel stays hidden and every page
//! works as before.

use crate::webui::url_encode;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use maud::{Html, html};

/// Which optional rows the page can honour; a row for a target the page
/// lacks would promise a key that does nothing.
#[derive(Clone, Copy, Default)]
pub(super) struct Shortcuts {
    pub new: bool,
    pub search: bool,
    pub edit: bool,
    /// The assignee and label pickers of the sidebar.
    pub pickers: bool,
    pub comment: bool,
    /// A form that Ctrl+Enter submits.
    pub submit: bool,
}

pub(super) fn help_panel(repo_name: &str, shortcuts: Shortcuts, locale: Locale) -> Html {
    let repo = url_encode(repo_name);
    html! {
        div id="issue-shortcuts" data-shortcuts-help="" data-keep="shortcuts" hidden role="dialog" aria-modal="true"
            aria-labelledby="issue-shortcuts-title" tabindex="-1"
            data-suggest-label=(t::composer_suggestions(locale)) {
            h3 id="issue-shortcuts-title" { (t::shortcuts_title(locale)) }
            ul {
                li { kbd { "g" } " " kbd { "i" } " " a data-shortcut="issues" href=(format!("/{repo}?view=issues")) { (t::shortcut_go_issues(locale)) } }
                @if shortcuts.new {
                    li { kbd { "c" } " " a data-shortcut="new" href=(format!("/{repo}?view=new_issue")) { (t::shortcut_new(locale)) } }
                }
                @if shortcuts.search {
                    li { kbd { "/" } " " (t::shortcut_search(locale)) }
                }
                @if shortcuts.edit {
                    li { kbd { "e" } " " (t::shortcut_edit(locale)) }
                }
                @if shortcuts.pickers {
                    li { kbd { "a" } " " (t::shortcut_assignees(locale)) }
                    li { kbd { "l" } " " (t::shortcut_labels(locale)) }
                    li { kbd { "Esc" } " " (t::shortcut_close_picker(locale)) }
                }
                @if shortcuts.comment {
                    li { kbd { "m" } " " (t::shortcut_comment(locale)) }
                }
                @if shortcuts.submit {
                    li { kbd { "Ctrl" } " " kbd { "Enter" } " " (t::shortcut_submit(locale)) }
                }
                li { kbd { "?" } " " (t::shortcut_help(locale)) }
            }
            p { button type="button" data-shortcuts-close="" { (t::shortcut_close(locale)) } }
        }
        script src=(crate::webui::issue_js_url()) defer {}
    }
}
