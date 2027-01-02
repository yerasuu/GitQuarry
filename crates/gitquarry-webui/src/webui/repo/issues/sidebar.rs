//! The issue page's side column: the state, then each field shown as its
//! current value, which for whoever can manage the issue is the summary of a
//! `<details>` picker posting just that field to `/_issues/field`. The
//! pickers are plain forms, so nothing here needs JavaScript; `style/app.js`
//! only adds the label filter on top. On a narrow screen the fields after
//! priority fold under a "details" checkbox (`style/issue-sidebar.css`).

use super::detail::confidential;
use super::fields::{FieldChoices, IssueField};
use super::when;
use crate::webui::PreEscaped;
use crate::webui::repo::components::{label_pill, unreadable_notice};
use crate::webui::{icons, repo_link};
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_i18n::web::repo::time as time_t;
use gitquarry_wire::tracker::{IssueSummary, MilestoneSummaryDto};
use maud::{Html, html};

/// The colour a label shows in when the repo no longer defines it.
const UNKNOWN_LABEL_COLOR: &str = "#999999";

pub(super) struct Sidebar<'a> {
    pub issue: &'a IssueSummary,
    pub config: &'a RepoConfig,
    pub choices: &'a FieldChoices<'a>,
    /// [`super::render_issue_actions`]'s block.
    pub state: Html,
    /// The block of the time logged on the issue.
    pub time: Html,
    /// The block of what the reader is told of the issue, empty for who can't choose.
    pub subscription: Html,
    /// What the milestone picker offers: the open ones plus the one the
    /// issue already holds.
    pub milestones: &'a [MilestoneSummaryDto],
    /// Milestones missing from `milestones` because they can't be read.
    pub unreadable_milestones: usize,
    /// Number and display title of the milestone the issue is on.
    pub milestone: Option<&'a (u64, String)>,
    pub can_manage: bool,
    /// Whether the reader may decide who sees the issue: mark it as
    /// confidential, take the mark off, and choose who is assigned to it
    /// meanwhile. Tracker refuses anyone else.
    pub can_mark: bool,
    pub repo_name: &'a str,
    pub csrf_html: &'a str,
    pub locale: Locale,
}

impl Sidebar<'_> {
    pub(super) fn render(&self) -> Html {
        let locale = self.locale;
        let issue = self.issue;
        html! {
            aside class="issue-sidebar" aria-label=(t::sidebar_label(locale)) {
                section class="sidebar-field" id="sidebar-state" {
                    h3 class="sidebar-field-title" { (t::state_label(locale)) }
                    (self.state)
                }
                @if issue.confidential || self.can_mark {
                    (self.section("sidebar-visibility", &t::visibility_label(locale), self.visibility_value(), None))
                }
                (self.section("sidebar-assignees", &t::assignees_label(locale), self.assignees_value(), self.assignees_picker()))
                (self.section("sidebar-priority", &t::priority_label(locale), self.choice_value(IssueField::Priority, issue.priority.as_deref()), self.choice_picker(IssueField::Priority)))
                input type="checkbox" id="issue-details-toggle" class="details-toggle-input";
                label for="issue-details-toggle" class="details-toggle-btn" { (t::details_toggle(locale)) }
                div class="sidebar-more" {
                    (self.section("sidebar-kind", &t::kind_label(locale), self.choice_value(IssueField::Kind, issue.kind.as_deref()), self.choice_picker(IssueField::Kind)))
                    (self.section("sidebar-labels", &t::labels_label(locale), self.labels_value(), self.labels_picker()))
                    (self.section("sidebar-milestone", &t::milestone_label(locale), self.milestone_value(), self.milestone_picker()))
                    @if self.can_manage {
                        (unreadable_notice(
                            self.unreadable_milestones,
                            gitquarry_i18n::web::repo::milestones::unreadable_milestones_warning,
                            locale,
                        ))
                    }
                    (self.section("sidebar-estimate", &t::estimate_label(locale), self.plain_value(issue.estimate.map(|p| t::estimate_points(locale, p)).as_deref()), self.estimate_picker()))
                    (self.section("sidebar-time-estimate", &time_t::estimate_label(locale), self.plain_value(issue.time_estimate.map(|m| t::duration(u64::from(m))).as_deref()), self.time_estimate_picker()))
                    (self.time)
                    (self.subscription)
                    (self.dates())
                }
            }
        }
    }

    fn section(&self, id: &str, heading: &str, value: Html, picker: Option<Html>) -> Html {
        html! {
            section class="sidebar-field" id=(id) {
                h3 class="sidebar-field-title" { (heading) }
                @if let Some(picker) = picker {
                    details class="picker" data-shortcut=[id.strip_prefix("sidebar-").filter(|n| matches!(*n, "assignees" | "labels"))] {
                        summary title=(t::sidebar_edit_field(self.locale, heading)) {
                            span class="sidebar-field-value" { (value) }
                            span class="picker-pencil" { (icons::pencil()) }
                            span class="sr-only" { " " (t::sidebar_edit(self.locale)) }
                        }
                        (picker)
                    }
                } @else {
                    div class="sidebar-field-value" { (value) }
                }
            }
        }
    }

    fn dates(&self) -> Html {
        let locale = self.locale;
        let issue = self.issue;
        let rows = [
            (t::created_label(locale), Some(issue.created_at.as_str())),
            (t::updated_label(locale), Some(issue.updated_at.as_str())),
            (t::closed_label(locale), issue.closed_at.as_deref()),
        ];
        html! {
            section class="sidebar-field" id="sidebar-dates" {
                h3 class="sidebar-field-title" { (t::dates_heading(locale)) }
                dl class="sidebar-dates" {
                    @for (label, stamp) in rows {
                        @if let Some(stamp) = stamp.filter(|s| !s.is_empty()) {
                            dt { (label) }
                            dd { (when::time(stamp, locale)) }
                        }
                    }
                }
            }
        }
    }

    /// The picker's form, carrying the issue and the field it saves.
    fn form(&self, field: &str, inner: Html) -> Html {
        html! {
            form method="post" action="/_issues/field" class="picker-form" data-live-save="" {
                (PreEscaped(self.csrf_html))
                input type="hidden" name="repo" value=(self.repo_name);
                input type="hidden" name="number" value=(self.issue.number);
                input type="hidden" name="field" value=(field);
                (inner)
                p { button type="submit" { (t::save_button(self.locale)) } }
            }
        }
    }

    fn none(&self) -> Html {
        html! { span class="muted" { (t::no_choice_option(self.locale)) } }
    }

    fn plain_value(&self, value: Option<&str>) -> Html {
        match value {
            Some(text) => html! { (text) },
            None => self.none(),
        }
    }

    fn milestone_link(&self) -> Option<Html> {
        self.milestone.map(|(number, title)| {
            html! { a href=(repo_link(self.repo_name, "milestone", "").number(*number).to_string()) { (title) } }
        })
    }

    fn milestone_value(&self) -> Html {
        match self.milestone {
            Some((_, title)) if self.can_manage => html! { (title) },
            _ => self.milestone_link().unwrap_or_else(|| self.none()),
        }
    }

    fn label_color(&self, name: &str) -> &str {
        self.config
            .labels
            .iter()
            .find(|l| l.name == name)
            .map_or(UNKNOWN_LABEL_COLOR, |l| l.color.as_str())
    }

    fn labels_value(&self) -> Html {
        if self.issue.labels.is_empty() {
            return self.none();
        }
        html! {
            @for name in &self.issue.labels {
                (label_pill(name, self.label_color(name))) " "
            }
        }
    }

    /// Every repo label, plus any the issue holds that the repo has since
    /// dropped: they stay ticked so saving the picker doesn't silently
    /// take them off.
    fn labels_picker(&self) -> Option<Html> {
        if !self.can_manage {
            return None;
        }
        let dropped = self
            .issue
            .labels
            .iter()
            .filter(|name| !self.config.labels.iter().any(|l| &l.name == *name));
        let entries: Vec<(&str, &str)> = self
            .config
            .labels
            .iter()
            .map(|l| (l.name.as_str(), l.color.as_str()))
            .chain(dropped.map(|name| (name.as_str(), UNKNOWN_LABEL_COLOR)))
            .collect();
        let locale = self.locale;
        Some(self.form(
            "labels",
            html! {
                @if entries.is_empty() {
                    p class="muted" { (t::sidebar_no_labels_defined(locale)) }
                } @else {
                    // Hidden until `style/app.js` runs: without it the box
                    // would be a control that does nothing.
                    input type="search" class="picker-filter" data-picker-filter hidden placeholder=(t::sidebar_filter_placeholder(locale)) aria-label=(t::sidebar_filter_placeholder(locale));
                    ul class="picker-list" {
                        @for (name, color) in &entries {
                            li data-filter-text=(name.to_lowercase()) {
                                label {
                                    input type="checkbox" name="label" value=(name) checked[self.issue.labels.iter().any(|l| l == name)];
                                    " " span class="label-swatch" data-label-swatch=(color) {} " " (name)
                                }
                            }
                        }
                    }
                }
            },
        ))
    }

    fn assignees_value(&self) -> Html {
        if self.issue.assignees.is_empty() {
            return self.none();
        }
        html! {
            @for name in &self.issue.assignees { span class="sidebar-person" { (name) } " " }
        }
    }

    fn assignees_picker(&self) -> Option<Html> {
        let confidential = self.issue.confidential;
        let hint = t::assignees_picker_hint(self.locale);
        (self.can_manage && (self.can_mark || !confidential)).then(|| {
            self.form(
                "assignees",
                html! {
                    input type="text" name="assignees" size="24" value=(self.issue.assignees.join(", ")) aria-label=(hint) placeholder=(hint)
                        data-suggest-users="/_users/suggest" data-suggest-list="" data-repo=(self.repo_name);
                    @if confidential { p class="muted" { (t::confidential_assign_hint(self.locale)) } }
                },
            )
        })
    }

    /// Who sees the issue, and the link to the page that asks before changing it.
    fn visibility_value(&self) -> Html {
        let (issue, locale) = (self.issue, self.locale);
        let (hint, action) = if issue.confidential {
            (t::confidential_hint(locale), t::make_public_button(locale))
        } else {
            (t::visibility_public_hint(locale), t::make_confidential_button(locale))
        };
        html! {
            p { (hint) }
            @if self.can_mark {
                a class="btn secondary" id="issue-visibility-link"
                    href=(confidential::link(self.repo_name, issue.number, !issue.confidential)) { (action) }
            }
        }
    }

    fn milestone_picker(&self) -> Option<Html> {
        self.can_manage.then(|| {
            let select = self.form(
                "milestone",
                crate::webui::repo::milestones::render_milestone_select(
                    None,
                    self.milestones,
                    self.unreadable_milestones,
                    self.issue.milestone,
                    self.locale,
                ),
            );
            html! {
                @if let Some(link) = self.milestone_link() { p { (link) } }
                (select)
            }
        })
    }

    fn choice_value(&self, field: IssueField, id: Option<&str>) -> Html {
        match id {
            Some(id) => self.choices.badge(field, id, self.locale),
            None => self.none(),
        }
    }

    fn choice_picker(&self, field: IssueField) -> Option<Html> {
        let (name, selected) = match field {
            IssueField::Priority => ("priority", self.issue.priority.as_deref()),
            IssueField::Kind => ("kind", self.issue.kind.as_deref()),
        };
        self.can_manage
            .then(|| self.form(name, self.choices.select(field, "picker", selected, self.locale)))
    }

    fn time_estimate_picker(&self) -> Option<Html> {
        let current = self.issue.time_estimate.map(|m| t::duration(u64::from(m)));
        self.can_manage.then(|| {
            self.form(
                "time_estimate",
                html! {
                    input type="text" name="time_estimate" value=(current.unwrap_or_default()) aria-label=(time_t::estimate_label(self.locale)) placeholder=(time_t::estimate_placeholder(self.locale));
                },
            )
        })
    }

    fn estimate_picker(&self) -> Option<Html> {
        let current = self.issue.estimate.map(|p| p.to_string()).unwrap_or_default();
        self.can_manage.then(|| {
            self.form(
                "estimate",
                html! {
                    input name="estimate" type="number" min="0" max="1000" value=(current) aria-label=(t::estimate_label(self.locale)) placeholder=(t::estimate_placeholder(self.locale));
                },
            )
        })
    }
}
