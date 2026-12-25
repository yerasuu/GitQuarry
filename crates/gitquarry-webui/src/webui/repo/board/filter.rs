//! The board's filter bar: label, assignee and milestone as query params of
//! the board view, applied server-side to the issue cards. A filter hides
//! every card that is not a matching issue (notes and merge requests carry
//! no labels), and turns dragging off because a drop position would count
//! only the visible cards.

use super::card::CardData;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::board as t;
use gitquarry_wire::tracker::{CardRefDto, MilestoneSummaryDto};
use maud::{Markup, html};
use std::collections::{BTreeSet, HashMap};

#[derive(Default)]
pub(super) struct BoardFilter<'a> {
    label: Option<&'a str>,
    assignee: Option<&'a str>,
    milestone: Option<u64>,
}

impl<'a> BoardFilter<'a> {
    pub(super) fn from_params(params: &'a HashMap<String, String>) -> Self {
        let get = |key: &str| params.get(key).map(|v| v.trim()).filter(|v| !v.is_empty());
        Self {
            label: get("label"),
            assignee: get("assignee"),
            milestone: get("milestone").and_then(|v| v.parse().ok()),
        }
    }

    pub(super) fn is_active(&self) -> bool {
        self.label.is_some() || self.assignee.is_some() || self.milestone.is_some()
    }

    pub(super) fn shows(&self, card: &CardRefDto, data: &CardData) -> bool {
        if !self.is_active() {
            return true;
        }
        let CardRefDto::Issue(number) = card else {
            return false;
        };
        let Some(issue) = data.issues.get(number) else {
            return false;
        };
        self.label.is_none_or(|l| issue.labels.iter().any(|x| x == l))
            && self.assignee.is_none_or(|a| issue.assignees.iter().any(|x| x == a))
            && self.milestone.is_none_or(|m| issue.milestone == Some(m))
    }

    pub(super) fn bar(
        &self,
        action: &str,
        label_names: &[&str],
        milestones: &[MilestoneSummaryDto],
        assignees: &BTreeSet<&str>,
        locale: Locale,
    ) -> Markup {
        html! {
            form method="get" action=(action) class="board-toolbar" {
                input type="hidden" name="view" value="board";
                select name="label" aria-label=(t::filter_label_aria(locale)) {
                    option value="" selected[self.label.is_none()] { (t::filter_label_any(locale)) }
                    @for name in label_names {
                        option value=(name) selected[self.label == Some(*name)] { (name) }
                    }
                }
                select name="milestone" aria-label=(t::filter_milestone_aria(locale)) {
                    option value="" selected[self.milestone.is_none()] { (t::filter_milestone_any(locale)) }
                    @for milestone in milestones {
                        option value=(milestone.number) selected[self.milestone == Some(milestone.number)] {
                            (milestone.title)
                        }
                    }
                }
                select name="assignee" aria-label=(t::filter_assignee_aria(locale)) {
                    option value="" selected[self.assignee.is_none()] { (t::filter_assignee_any(locale)) }
                    @for name in assignees {
                        option value=(name) selected[self.assignee == Some(name)] { (name) }
                    }
                    // A shared link may name someone with no card here.
                    @if let Some(name) = self.assignee.filter(|name| !assignees.contains(name)) {
                        option value=(name) selected { (name) }
                    }
                }
                button type="submit" { (t::filter_button(locale)) }
                @if self.is_active() {
                    " " a href=(format!("{action}?view=board")) { (t::filter_clear(locale)) }
                }
            }
            @if self.is_active() {
                p class="muted" { (t::filter_active_hint(locale)) }
            }
        }
    }
}
