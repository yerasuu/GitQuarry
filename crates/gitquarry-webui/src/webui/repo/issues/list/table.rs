//! The list's table: one row per issue, with the sortable columns' headers as
//! links. A narrow screen stacks each row (`style/issue-list.css`).

use super::{IssueListQuery, IssueSort};
use crate::webui::repo::components::label_pill;
use crate::webui::repo::issues::fields::{FieldChoices, IssueField};
use crate::webui::repo::issues::pending::PendingQuestions;
use crate::webui::repo::issues::{confidential_badge, state_label, status_badge_class, when};
use crate::webui::{identicon, repo_link};
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{IssueSummary, MilestoneSummaryDto};
use maud::{Html, html};
use std::collections::HashMap;

/// Assignees a row draws; the rest are counted. Bounds the account records
/// one page of the list reads for avatars.
pub(super) const SHOWN_ASSIGNEES: usize = 3;

pub(super) struct IssueTable<'a> {
    pub repo_name: &'a str,
    pub query: &'a IssueListQuery,
    pub choices: &'a FieldChoices<'a>,
    pub config: &'a RepoConfig,
    pub milestones: &'a [MilestoneSummaryDto],
    /// Avatar content types of the accounts that have one.
    pub avatars: &'a HashMap<String, String>,
    pub issues: &'a [IssueSummary],
    pub empty_hint: &'a str,
    pub pending: &'a PendingQuestions,
    pub locale: Locale,
}

impl IssueTable<'_> {
    /// `selectable` adds the bulk form's checkbox column.
    pub(super) fn render(&self, selectable: bool) -> Html {
        let locale = self.locale;
        let label_colors: HashMap<&str, &str> = self
            .config
            .labels
            .iter()
            .map(|l| (l.name.as_str(), l.color.as_str()))
            .collect();
        let milestone_titles: HashMap<u64, &str> =
            self.milestones.iter().map(|m| (m.number, m.title.as_str())).collect();
        let current = self.query.sort;
        let number_next = if current == IssueSort::Newest {
            IssueSort::Oldest
        } else {
            IssueSort::Newest
        };
        let number_order = match current {
            IssueSort::Newest => Some("descending"),
            IssueSort::Oldest => Some("ascending"),
            IssueSort::Updated | IssueSort::Priority => None,
        };
        let descending = |sort: IssueSort| (current == sort).then_some("descending");
        html! {
            div class="table-scroll" {
            table class="list issue-rows issue-list" {
                tr {
                    @if selectable {
                        th scope="col" {
                            span class="sr-only" { (t::select_column_label(locale)) }
                            // Only a script can tick the rows, so only a script shows it.
                            input type="checkbox" data-bulk-all="" aria-label=(t::select_all_label(locale)) hidden;
                        }
                    }
                    th scope="col" { (t::kind_label(locale)) }
                    (self.sort_header(&t::number_column(locale), number_next, number_order))
                    th scope="col" class="issue-title-head" { (t::title_column(locale)) }
                    (self.sort_header(&t::priority_label(locale), IssueSort::Priority, descending(IssueSort::Priority)))
                    th scope="col" { (t::status_column(locale)) }
                    th scope="col" { (t::assignees_label(locale)) }
                    th scope="col" { (t::milestone_label(locale)) }
                    (self.sort_header(&t::updated_column(locale), IssueSort::Updated, descending(IssueSort::Updated)))
                }
                @if self.issues.is_empty() {
                    tr { td colspan=(if selectable { "9" } else { "8" }) { div class="empty-state" { div class="empty-state-title" { (self.empty_hint) } } } }
                }
                @for issue in self.issues {
                    tr {
                        @if selectable {
                            td { input type="checkbox" name="numbers" value=(issue.number) aria-label=(t::select_issue_label(locale, issue.number)); }
                        }
                        td class=[issue.kind.is_none().then_some("issue-blank")] {
                            @if let Some(id) = &issue.kind { (self.choices.badge(IssueField::Kind, id, locale)) }
                        }
                        td class="issue-number" { (issue.number) }
                        (self.title_cell(issue, &label_colors))
                        td class=[issue.priority.is_none().then_some("issue-blank")] {
                            @if let Some(id) = &issue.priority { (self.choices.badge(IssueField::Priority, id, locale)) }
                        }
                        td { span class=(status_badge_class(issue.status)) { (state_label(issue, self.config, locale)) } }
                        (self.assignee_cell(&issue.assignees))
                        td class=(if issue.milestone.is_some() { "issue-milestone" } else { "issue-blank" }) {
                            @if let Some(number) = issue.milestone {
                                @if let Some(title) = milestone_titles.get(&number) { (title) } @else { "#" (number) }
                            }
                        }
                        td class=(if issue.updated_at.is_empty() { "issue-blank" } else { "issue-updated muted" }) {
                            @if !issue.updated_at.is_empty() { (when::time(&issue.updated_at, locale)) }
                        }
                    }
                }
            }
            }
        }
    }

    /// A header that orders the list by `sort`, back on the first page.
    /// `order` is `aria-sort`'s value while the list is ordered by this column.
    fn sort_header(&self, label: &str, sort: IssueSort, order: Option<&str>) -> Html {
        let href = self.query.with_sort(sort).link(self.repo_name, self.query.status, 1);
        html! {
            th scope="col" aria-sort=[order] {
                a href=(href) { (label) }
                @match order {
                    Some("ascending") => span aria-hidden="true" { " ↑" },
                    Some(_) => span aria-hidden="true" { " ↓" },
                    None => {}
                }
            }
        }
    }

    /// The title, with the labels and the checklist progress under it.
    fn title_cell(&self, issue: &IssueSummary, label_colors: &HashMap<&str, &str>) -> Html {
        let (done, total) = crate::webui::markdown::task_counts(&issue.body);
        html! {
            td class="issue-title-cell" {
                a href=(repo_link(self.repo_name, "issue", "").number(issue.number).to_string()) { (issue.title) }
                (confidential_badge(issue.confidential, self.locale))
                (self.pending.badge(issue.number, self.locale))
                @if total > 0 || !issue.labels.is_empty() {
                    div class="issue-meta" {
                        @for name in &issue.labels {
                            (label_pill(name, label_colors.get(name.as_str()).copied().unwrap_or("#999999"))) " "
                        }
                        @if total > 0 { span class="muted" { (t::task_progress(self.locale, done, total)) } }
                    }
                }
            }
        }
    }

    fn assignee_cell(&self, assignees: &[String]) -> Html {
        let rest = assignees.get(SHOWN_ASSIGNEES..).unwrap_or_default();
        html! {
            td class=(if assignees.is_empty() { "issue-blank" } else { "issue-assignees" }) {
                @for name in assignees.iter().take(SHOWN_ASSIGNEES) {
                    span class="issue-assignee" title=(name) {
                        (identicon::account_avatar(name, self.avatars.get(name).map(String::as_str)))
                        span class="sr-only" { (name) }
                    }
                }
                @if !rest.is_empty() {
                    span class="muted" title=(rest.join(", ")) { "+" (rest.len()) span class="sr-only" { " " (rest.join(", ")) } }
                }
            }
        }
    }
}
