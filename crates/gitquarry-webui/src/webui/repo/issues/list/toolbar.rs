//! The filter bar over the list: one GET form, with the less used filters
//! folded under "more filters", then the quick filters and "new task". The
//! folded controls are still submitted, so none of this needs JavaScript.

use super::{IssueListQuery, IssueSort, MilestoneFilter, NONE};
use crate::webui::repo::issues::fields::{FieldChoices, IssueField};
use crate::webui::url_encode;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_i18n::web::repo::questions as questions_t;
use gitquarry_wire::tracker::{AssigneeFilter, MilestoneSummaryDto};
use maud::{Html, html};

pub(super) struct Toolbar<'a> {
    pub repo_name: &'a str,
    pub query: &'a IssueListQuery,
    pub choices: &'a FieldChoices<'a>,
    pub config: &'a RepoConfig,
    pub milestones: &'a [MilestoneSummaryDto],
    pub locale: Locale,
}

impl Toolbar<'_> {
    pub(super) fn filters(&self) -> Html {
        let (query, locale) = (self.query, self.locale);
        let label_names: Vec<&str> = self.config.labels.iter().map(|label| label.name.as_str()).collect();
        // A value the pickers don't offer (a stale link) stays selected, so the
        // form shows what is being filtered on.
        let orphan_label = query
            .label
            .as_deref()
            .filter(|name| *name != NONE && !label_names.contains(name));
        let orphan_milestone = match query.milestone {
            Some(MilestoneFilter::Number(number)) if !self.milestones.iter().any(|m| m.number == number) => {
                Some(number)
            }
            _ => None,
        };
        let sorts = [
            (IssueSort::Newest, t::sort_newest_option(locale)),
            (IssueSort::Oldest, t::sort_oldest_option(locale)),
            (IssueSort::Updated, t::sort_updated_option(locale)),
            (IssueSort::Priority, t::sort_priority_option(locale)),
        ];
        let folded = [query.priority.is_some(), query.kind.is_some(), query.author.is_some()]
            .into_iter()
            .filter(|set| *set)
            .count();
        html! {
            form method="get" action=(format!("/{}", url_encode(self.repo_name))) class="issue-filters" {
                input type="hidden" name="view" value="issues";
                input type="hidden" name="status" value=(query.status);
                @if query.asked_me {
                    input type="hidden" name="asked" value="me";
                }
                input id="issue-query" data-shortcut="search" name="q" size="32" value=(query.q) aria-label=(t::query_input_label(locale))
                    placeholder=(t::query_placeholder(locale)) aria-invalid=[query.q_error.as_ref().map(|_| "true")]
                    aria-describedby=[query.q_error.as_ref().map(|_| "issue-query-error")];
                input name="assignee" size="12" value=(query.assignee.as_deref().unwrap_or("")) placeholder=(t::assignee_filter_placeholder(locale)) aria-label=(t::assignee_filter_placeholder(locale));
                select name="label" aria-label=(t::label_filter_label(locale)) {
                    option value="" selected[query.label.is_none()] { (t::any_label_option(locale)) }
                    option value=(NONE) selected[query.label.as_deref() == Some(NONE)] { (t::no_choice_option(locale)) }
                    @for name in &label_names {
                        option value=(name) selected[query.label.as_deref() == Some(*name)] { (name) }
                    }
                    @if let Some(name) = orphan_label {
                        option value=(name) selected { (name) }
                    }
                }
                select name="milestone" aria-label=(t::milestone_filter_label(locale)) {
                    option value="" selected[query.milestone.is_none()] { (t::any_milestone_option(locale)) }
                    option value=(NONE) selected[query.milestone == Some(MilestoneFilter::None)] { (t::no_choice_option(locale)) }
                    @for milestone in self.milestones {
                        option value=(milestone.number) selected[query.milestone == Some(MilestoneFilter::Number(milestone.number))] { (milestone.title) }
                    }
                    @if let Some(number) = orphan_milestone {
                        option value=(number) selected { (number) }
                    }
                }
                details class="dropdown issue-menu issue-more-filters" {
                    summary { (t::more_filters(locale, folded)) }
                    div class="dropdown-menu" {
                        (self.choices.filter_select(IssueField::Priority, query.priority.as_deref(), locale))
                        (self.choices.filter_select(IssueField::Kind, query.kind.as_deref(), locale))
                        input name="author" size="12" value=(query.author.as_deref().unwrap_or("")) placeholder=(t::author_filter_placeholder(locale)) aria-label=(t::author_filter_placeholder(locale));
                        select name="sort" aria-label=(t::sort_label(locale)) {
                            @for (sort, label) in &sorts {
                                option value=(sort.param()) selected[query.sort == *sort] { (label) }
                            }
                        }
                    }
                }
                button type="submit" { (t::search_button(locale)) }
            }
        }
    }

    /// The quick filters and "new task", which only a signed-in user has.
    pub(super) fn actions(&self) -> Html {
        let (query, locale, repo_name) = (self.query, self.locale, self.repo_name);
        let Some(me) = query.me.as_deref() else {
            return html! {};
        };
        let assigned = query.effective.assignee == Some(AssigneeFilter::Me);
        let created = query.effective.author.as_deref() == Some(me);
        let assigned_link =
            query
                .with_assignee((!assigned).then_some(AssigneeFilter::Me))
                .link(repo_name, query.status, 1);
        let created_link = query
            .with_author((!created).then(|| me.to_owned()))
            .link(repo_name, query.status, 1);
        let asked_link = query.with_asked_me(!query.asked_me).link(repo_name, query.status, 1);
        html! {
            div class="issue-actions-row" {
                p id="issue-quick-filters" class="quick-filters" aria-label=(t::quick_filters_label(locale)) {
                    a id="quick-assigned-to-me" class=(if assigned { "btn active" } else { "btn secondary" })
                        aria-pressed=(assigned) href=(assigned_link) { (t::quick_assigned_to_me(locale)) }
                    " "
                    a id="quick-created-by-me" class=(if created { "btn active" } else { "btn secondary" })
                        aria-pressed=(created) href=(created_link) { (t::quick_created_by_me(locale)) }
                    " "
                    a id="quick-asked-me" class=(if query.asked_me { "btn active" } else { "btn secondary" })
                        aria-pressed=(query.asked_me) href=(asked_link) { (questions_t::quick_for_me(locale)) }
                }
                @if !self.config.archived {
                    a class="btn issue-new-link" data-task-new="" href=(format!("/{}?view=new_issue", url_encode(repo_name))) { (t::new_issue_button(locale)) }
                }
            }
        }
    }
}
