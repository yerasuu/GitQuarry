//! What changes the issue without editing its text: its state, and the lock
//! and pin toggles.

use super::super::{state_label, status_badge_class, when};
use crate::webui::PreEscaped;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{IssueStatus, IssueSummary};
use maud::{Html, html};

/// State, state selector and close/reopen button, wrapped in
/// `#issue-actions` — same `data-async`/`data-async-target` fragment shape
/// `webui::repo::pulls::render_pr_actions` already uses, so a change of
/// state refreshes just this block instead of the whole page. The selector
/// only appears once the repo has its own workflow: on the default pair it
/// would just repeat the close/reopen button.
///
/// `open_children` is [`super::super::open_children`]'s: closing over them is
/// allowed, after a notice and a confirmation.
pub(in super::super) fn render_issue_actions(
    issue: &IssueSummary,
    config: &RepoConfig,
    can_manage: bool,
    open_children: Option<&str>,
    repo_name: &str,
    csrf_html: &str,
    locale: Locale,
) -> Html {
    html! {
        div id="issue-actions" {
            p class="issue-state" { span class=(status_badge_class(issue.status)) { (state_label(issue, config, locale)) } }
            @if issue.status == IssueStatus::Closed {
                @if let Some(by) = &issue.closed_by {
                    p class="muted" {
                        (t::closed_by_prefix(locale)) (by)
                        @if let Some(at) = &issue.closed_at { " " (when::time(at, locale)) }
                    }
                }
            }
            @if can_manage && !config.workflow_states.is_empty() {
                form method="post" action="/_issues/transition" class="inline-form" data-async data-async-target="#issue-actions" {
                    (PreEscaped(csrf_html))
                    input type="hidden" name="repo" value=(repo_name);
                    input type="hidden" name="number" value=(issue.number);
                    select name="state" aria-label=(t::state_label(locale)) {
                        @for state in &config.workflow_states {
                            option value=(state.id) selected[state.id == issue.state] { (state.name) }
                        }
                    }
                    button type="submit" { (t::move_to_state_button(locale)) }
                }
            }
            @if can_manage {
                @match issue.status {
                    IssueStatus::Open => {
                        @if let Some(count) = open_children {
                            p class="alert alert-warn" id="issue-open-subtasks" { (t::open_subtasks_notice(locale, count)) }
                        }
                        form method="post" action="/_issues/close" class="inline-form" data-async data-async-target="#issue-actions"
                            data-confirm=[open_children.map(|count| t::close_open_subtasks_confirm(locale, count))] {
                            (PreEscaped(csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="number" value=(issue.number);
                            button type="submit" { (t::close_button(locale)) }
                        }
                    }
                    IssueStatus::Closed => {
                        form method="post" action="/_issues/reopen" class="inline-form" data-async data-async-target="#issue-actions" {
                            (PreEscaped(csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="number" value=(issue.number);
                            button type="submit" { (t::reopen_button(locale)) }
                        }
                    }
                }
            }
        }
    }
}

/// The "more actions" menu with the lock and pin toggles, each a form naming
/// the state it asks for, for `Developer`+ on the repo: tracker refuses
/// anyone else.
pub(super) fn render_moderation(issue: &IssueSummary, repo_name: &str, csrf_html: &str, locale: Locale) -> Html {
    let toggle = |id: &str, action: &str, enabled: bool, label: String| {
        html! {
            form method="post" action=(action) class="dropdown-form" id=(id) {
                (PreEscaped(csrf_html))
                input type="hidden" name="repo" value=(repo_name);
                input type="hidden" name="number" value=(issue.number);
                input type="hidden" name="enabled" value=(if enabled { "1" } else { "0" });
                @if let Some(version) = &issue.version {
                    input type="hidden" name="version" value=(version);
                }
                button type="submit" { (label) }
            }
        }
    };
    let (lock_label, pin_label) = (
        if issue.locked {
            t::unlock_button(locale)
        } else {
            t::lock_button(locale)
        },
        if issue.pinned {
            t::unpin_button(locale)
        } else {
            t::pin_button(locale)
        },
    );
    html! {
        details class="dropdown issue-more" id="issue-moderation" {
            summary class="btn secondary" aria-label=(t::more_actions_label(locale)) { "⋯" }
            div class="dropdown-menu" {
                (toggle("issue-pin-form", "/_issues/pin", !issue.pinned, pin_label))
                (toggle("issue-lock-form", "/_issues/lock", !issue.locked, lock_label))
            }
        }
    }
}
