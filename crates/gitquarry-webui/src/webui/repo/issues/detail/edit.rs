//! Edit mode (`&edit=1`): title and description as one form. The title field
//! sits in the page head and joins the form by its `form` attribute.

use super::EDIT_FORM;
use crate::webui::PreEscaped;
use crate::webui::repo::composer;
use crate::webui::repo_link;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::IssueSummary;
use maud::{Html, html};

/// The other fields are sent back as they were rendered: the handler replaces
/// all of them, and the version check refuses the save if any moved since.
pub(super) fn render(issue: &IssueSummary, repo_name: &str, csrf_html: &str, locale: Locale) -> Html {
    let back = repo_link(repo_name, "issue", "").number(issue.number).to_string();
    html! {
        form method="post" action="/_issues/edit" id=(EDIT_FORM) class="issue-edit" {
            (PreEscaped(csrf_html))
            input type="hidden" name="repo" value=(repo_name);
            input type="hidden" name="number" value=(issue.number);
            @if let Some(version) = &issue.version {
                input type="hidden" name="version" value=(version);
            }
            input type="hidden" name="labels" value=(issue.labels.join(", "));
            input type="hidden" name="assignees" value=(issue.assignees.join(", "));
            input type="hidden" name="milestone" value=[issue.milestone];
            input type="hidden" name="priority" value=[issue.priority.as_deref()];
            input type="hidden" name="kind" value=[issue.kind.as_deref()];
            div class="field" {
                label class="sr-only" for="issue-edit-body" { (t::body_label(locale)) }
                (composer::composer_textarea("issue-edit-body", "body", repo_name, &issue.body))
            }
            p class="issue-edit-buttons" {
                button type="submit" { (t::save_button(locale)) }
                " " a class="btn secondary" href=(back) { (t::cancel_link(locale)) }
            }
        }
    }
}
