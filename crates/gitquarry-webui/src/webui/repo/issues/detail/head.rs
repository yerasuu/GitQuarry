//! The top of the page: where the issue hangs, what it is called and who
//! opened it.

use super::super::fields::{FieldChoices, IssueField};
use super::super::{confidential_badge, when};
use super::{EDIT_FORM, actions};
use crate::webui::flash::kept;
use crate::webui::repo_link;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{IssueRelationsDto, IssueSummary};
use maud::{Html, html};

fn render_ancestors(issue: &IssueSummary, relations: &IssueRelationsDto, repo_name: &str, locale: Locale) -> Html {
    html! {
        @if !relations.ancestors.is_empty() {
            nav aria-label=(t::hierarchy_nav_label(locale)) {
                ol class="breadcrumb" {
                    @for ancestor in &relations.ancestors {
                        li class="breadcrumb-item" {
                            a href=(repo_link(repo_name, "issue", "").number(ancestor.number).to_string()) { "#" (ancestor.number) " " (ancestor.title) }
                            (confidential_badge(ancestor.confidential, locale))
                        }
                        li class="breadcrumb-sep" aria-hidden="true" { "/" }
                    }
                    li class="breadcrumb-item current" aria-current="page" { "#" (issue.number) }
                }
            }
        }
    }
}

pub(super) struct Head<'a> {
    pub issue: &'a IssueSummary,
    pub relations: &'a IssueRelationsDto,
    pub choices: &'a FieldChoices<'a>,
    /// The title is the edit form's field instead of a heading.
    pub editing: bool,
    pub can_manage: bool,
    pub can_moderate: bool,
    pub repo_name: &'a str,
    pub csrf_html: &'a str,
    pub locale: Locale,
}

impl Head<'_> {
    pub(super) fn render(&self) -> Html {
        let (issue, locale) = (self.issue, self.locale);
        let edit_link = repo_link(self.repo_name, "issue", "").number(issue.number).to_string() + "&edit=1";
        html! {
            header class="issue-head" {
                (render_ancestors(issue, self.relations, self.repo_name, locale))
                div class="issue-title-row" {
                    @if self.editing {
                        label class="sr-only" for="issue-edit-title" { (t::title_label(locale)) }
                        input id="issue-edit-title" class="issue-title-input" name="title" form=(EDIT_FORM)
                            value=(kept("edit_title").unwrap_or_else(|| issue.title.clone())) data-shortcut="edit";
                        (confidential_badge(issue.confidential, locale))
                    } @else {
                        h2 class="tracker-title" {
                            @if let Some(kind) = &issue.kind { (self.choices.badge(IssueField::Kind, kind, locale)) " " }
                            span class="muted" { "#" (issue.number) } " " (issue.title)
                            (confidential_badge(issue.confidential, locale))
                            @if issue.locked { " " span class="badge warn" id="issue-locked-badge" { (t::locked_badge(locale)) } }
                            @if issue.pinned { " " span class="badge accent" id="issue-pinned-badge" { (t::pinned_badge(locale)) } }
                        }
                        div class="issue-head-actions" {
                            @if self.can_manage {
                                a class="btn secondary" id="issue-edit-link" href=(edit_link) data-shortcut="edit" { (t::edit_button(locale)) }
                            }
                            @if self.can_moderate {
                                (actions::render_moderation(issue, self.repo_name, self.csrf_html, locale))
                            }
                        }
                    }
                }
                p class="muted issue-byline" {
                    (t::opened_by_prefix(locale)) (issue.author) " " (when::time(&issue.created_at, locale))
                    @if !issue.updated_at.is_empty() && issue.updated_at != issue.created_at {
                        " · " (t::updated_prefix(locale)) (when::time(&issue.updated_at, locale))
                    }
                }
            }
        }
    }
}
