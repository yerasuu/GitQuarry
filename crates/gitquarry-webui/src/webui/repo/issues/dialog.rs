//! The "new task" dialog of the board and the issue list, driven by
//! `style/task-dialog.js`. Without that script it stays closed and the buttons
//! that would open it are plain links to the new-issue page.

use super::fields::FieldChoices;
use super::new::{NewIssuePage, common_fields};
use crate::webui::PreEscaped;
use crate::webui::repo::composer;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::MilestoneSummaryDto;
use maud::{Html, html};

pub(in crate::webui::repo) struct TaskDialog<'a> {
    pub repo_name: &'a str,
    pub config: &'a RepoConfig,
    /// The open ones.
    pub milestones: &'a [MilestoneSummaryDto],
    pub unreadable_milestones: usize,
    /// The page's `csrf` hidden field.
    pub csrf_html: &'a str,
}

impl TaskDialog<'_> {
    /// The dialog and the scripts it needs, once per page. `issue_script` is
    /// `false` where the page already loads `issue.js` for something else.
    pub(in crate::webui::repo) fn render(&self, issue_script: bool, locale: Locale) -> Html {
        let templates = Default::default();
        let page = NewIssuePage {
            repo_name: self.repo_name,
            templates: &templates,
            draft: Default::default(),
            config: self.config,
            milestones: self.milestones,
            unreadable_milestones: self.unreadable_milestones,
            logged_in: true,
            error: None,
        };
        let choices = FieldChoices::new(self.config);
        html! {
            dialog id="task-dialog" class="task-dialog" aria-labelledby="task-dialog-heading"
                data-heading=(t::new_issue_heading(locale))
                data-discard=(t::task_discard_confirm(locale))
                data-failed=(t::task_request_failed(locale))
                data-unconfirmed=(t::task_unconfirmed(locale))
                data-signed-out=(t::task_signed_out(locale))
                data-stale=(t::task_page_stale(locale)) {
                form method="post" action="/_issues" class="task-form" {
                    (PreEscaped(self.csrf_html))
                    input type="hidden" name="repo" value=(self.repo_name);
                    input type="hidden" name="dialog" value="1";
                    input type="hidden" name="column" disabled;
                    input type="hidden" name="column_name" disabled;
                    input type="hidden" name="editor" value="1" disabled;
                    header class="task-dialog-head" {
                        h2 id="task-dialog-heading" { (t::new_issue_heading(locale)) }
                        button type="button" class="secondary" data-task-close="" aria-label=(t::cancel_link(locale)) { "\u{d7}" }
                    }
                    p class="alert flash flash-err" role="alert" data-task-error="" hidden {}
                    p class="muted" role="status" data-task-status="" {}
                    div class="task-dialog-body" {
                        div class="task-dialog-main" {
                            div class="field" {
                                label for="task-title" { (t::title_label(locale)) }
                                input id="task-title" name="title" class="issue-title-input" autocomplete="off" autofocus;
                            }
                            div class="field" {
                                label for="task-body" { (t::body_label(locale)) }
                                (composer::composer_textarea_without_draft("task-body", "body", self.repo_name))
                            }
                        }
                        div class="task-dialog-side" {
                            (common_fields(&page, &choices, "task", locale))
                        }
                    }
                    footer class="task-dialog-foot" {
                        button type="button" class="secondary" data-task-editor="" { (t::task_full_editor(locale)) }
                        span class="task-dialog-spacer" {}
                        label class="issue-check" {
                            input type="checkbox" name="another" value="1";
                            " " (t::task_create_another(locale))
                        }
                        button type="button" class="secondary" data-task-close="" { (t::cancel_link(locale)) }
                        button type="submit" data-task-create="" { (t::create_issue_button(locale)) }
                    }
                    p class="task-dialog-existing" {
                        button type="button" class="secondary" data-task-existing="" hidden {
                            (t::task_add_existing(locale))
                        }
                    }
                }
            }
            (composer::composer_script(locale))
            @if issue_script {
                script src=(crate::webui::issue_js_url()) defer {}
            }
            script src=(crate::webui::task_dialog_js_url()) defer {}
        }
    }
}
