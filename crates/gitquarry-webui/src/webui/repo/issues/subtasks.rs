//! The subtasks of an issue page: its direct children, how far along they are,
//! and the two forms that hang one more under it.

use super::fields::{FieldChoices, IssueField};
use super::{confidential_badge, status_label};
use crate::webui::flash::kept;
use crate::webui::{PreEscaped, repo_link, url_encode};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{IssueRefDto, IssueRelationsDto, IssueStatus, IssueSummary};
use maud::{Html, html};

/// How many children are still open, or `None` for none. A cut list reads
/// `N+`, and says so even when every child it shows is closed.
pub(super) fn open_children(relations: &IssueRelationsDto) -> Option<String> {
    let children = &relations.children;
    let open = children.issues.iter().filter(|c| c.status == IssueStatus::Open).count();
    match (open, children.partial) {
        (0, false) => None,
        (open, false) => Some(open.to_string()),
        (open, true) => Some(format!("{open}+")),
    }
}

pub(super) struct Subtasks<'a> {
    pub issue: &'a IssueSummary,
    pub relations: &'a IssueRelationsDto,
    pub choices: &'a FieldChoices<'a>,
    pub can_manage: bool,
    pub repo_name: &'a str,
    pub csrf_html: &'a str,
    pub locale: Locale,
}

impl Subtasks<'_> {
    /// Nothing at all for an issue with no children whose reader can't, or
    /// whose kind doesn't let them, add one.
    pub(super) fn render(&self) -> Html {
        let children = &self.relations.children;
        let locale = self.locale;
        let offers_forms = self.can_manage && self.choices.has_kind_under(self.issue.kind.as_deref());
        html! {
            @if !children.issues.is_empty() || offers_forms {
                section id="issue-subtasks" {
                    h3 class="subhead" { (t::subtasks_heading(locale)) }
                    @if !children.issues.is_empty() {
                        (self.progress())
                        ul class="subtasks" {
                            @for child in &children.issues { (self.row(child)) }
                        }
                        @if children.partial { p class="muted" { (t::list_partial_hint(locale)) } }
                    }
                    @if offers_forms {
                        (self.create_form())
                        (self.add_form())
                    }
                }
            }
        }
    }

    /// Direct children only, points only once one of them has an estimate.
    fn progress(&self) -> Html {
        let children = &self.relations.children.issues;
        let closed = || children.iter().filter(|c| c.status == IssueStatus::Closed);
        let estimate = |child: &IssueRefDto| child.child.as_ref().and_then(|detail| detail.estimate);
        let points = children.iter().any(|c| estimate(c).is_some()).then(|| {
            (
                sum(closed().filter_map(estimate)),
                sum(children.iter().filter_map(estimate)),
            )
        });
        let (done, total) = (closed().count(), children.len());
        let summary = t::subtasks_progress(self.locale, done, total);
        html! {
            div class="subtask-progress" {
                progress class="milestone-bar" value=(done) max=(total) aria-label=(summary) { (done) "/" (total) }
                p class="muted" {
                    (summary)
                    @if let Some((done, total)) = points { " · " (t::subtasks_points(self.locale, done, total)) }
                }
            }
        }
    }

    fn row(&self, child: &IssueRefDto) -> Html {
        let locale = self.locale;
        let detail = child.child.as_ref();
        let around = detail.and_then(|detail| detail.around.as_ref());
        html! {
            li class="subtask" {
                @if let Some(kind) = &child.kind { (self.choices.badge(IssueField::Kind, kind, locale)) " " }
                a href=(repo_link(self.repo_name, "issue", "").number(child.number).to_string()) { "#" (child.number) " " (child.title) }
                (confidential_badge(child.confidential, locale))
                " (" (status_label(child.status, locale)) ")"
                @if let Some(around) = around {
                    @if around.total > 0 {
                        " " span class="muted" title=(t::subtasks_progress(locale, around.closed, around.total)) { "(" (around.closed) "/" (around.total) ")" }
                    }
                    @if around.blocked && child.status == IssueStatus::Open {
                        " " span class="badge warn" { (t::subtask_blocked_badge(locale)) }
                    }
                }
                @if let Some(detail) = detail {
                    @if !detail.assignees.is_empty() {
                        " " span class="muted subtask-assignees" { (detail.assignees.join(", ")) }
                    }
                    @if let Some(points) = detail.estimate {
                        " " span class="muted" { (t::estimate_points(locale, points)) }
                    }
                }
            }
        }
    }

    fn form(&self, action: &str, inner: Html) -> Html {
        html! {
            form method="post" action=(action) class="subtask-form" {
                (PreEscaped(self.csrf_html))
                input type="hidden" name="repo" value=(self.repo_name);
                input type="hidden" name="number" value=(self.issue.number);
                (inner)
            }
        }
    }

    fn create_form(&self) -> Html {
        let locale = self.locale;
        self.form(
            "/_issues/subtasks",
            html! {
                (self.choices.select_under(self.issue.kind.as_deref(), locale))
                input type="text" name="title" size="40" value=[kept("title")] required aria-label=(t::subtask_title_label(locale)) placeholder=(t::subtask_title_label(locale));
                @if self.issue.confidential {
                    input type="hidden" name="confidential_offered" value="1";
                    label class="issue-check" title=(t::confidential_new_hint(locale)) {
                        input type="checkbox" name="confidential" value="1" checked;
                        " " (t::confidential_badge(locale))
                    }
                }
                button type="submit" { (t::subtask_create_button(locale)) }
                a id="subtask-all-fields" href=(format!("/{}?view=new_issue&parent={}", url_encode(self.repo_name), self.issue.number)) {
                    (t::create_with_all_fields_link(locale))
                }
            },
        )
    }

    fn add_form(&self) -> Html {
        let locale = self.locale;
        self.form(
            "/_issues/subtasks/add",
            html! {
                label for="subtask-existing" { (t::subtask_existing_label(locale)) }
                input type="text" id="subtask-existing" name="child" size="8" value=[kept("child")] required placeholder="#"
                    data-suggest-issues="/_issues/suggest" data-suggest-exclude=(self.issue.number) data-repo=(self.repo_name);
                button type="submit" { (t::subtask_add_button(locale)) }
            },
        )
    }
}

fn sum(points: impl Iterator<Item = u32>) -> u64 {
    points.map(u64::from).sum()
}
