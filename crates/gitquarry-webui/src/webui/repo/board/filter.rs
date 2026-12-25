//! The board's toolbar: a text search, label, milestone and assignee, plus the
//! "only mine" and "unassigned" switches, all query params of the board view
//! and applied server-side. A card without the attribute a filter asks about
//! (a note has no labels or assignees, a merge request no milestone) is
//! hidden by it. Filtering turns dragging off because a drop position would
//! count only the visible cards.

use super::card::CardData;
use crate::webui::{AppError, url_encode};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::board as t;
use gitquarry_wire::tracker::{CardRefDto, MilestoneSummaryDto};
use maud::{Markup, html};
use std::collections::{BTreeSet, HashMap};

/// A search is matched against every card on the board and echoed into the
/// page's links, so it has a bound.
const MAX_SEARCH_CHARS: usize = 100;

pub(super) struct BoardFilter<'a> {
    search: Option<&'a str>,
    label: Option<&'a str>,
    assignee: Option<&'a str>,
    milestone: Option<u64>,
    /// The signed-in user, when the page is read by one.
    me: Option<&'a str>,
    only_mine: bool,
    unassigned: bool,
}

impl<'a> BoardFilter<'a> {
    /// `me` is the viewer's username: without one, `mine=1` has nobody to
    /// match and is ignored.
    ///
    /// # Errors
    ///
    /// A search longer than [`MAX_SEARCH_CHARS`] or holding control
    /// characters.
    pub(super) fn from_params(
        params: &'a HashMap<String, String>,
        me: Option<&'a str>,
        locale: Locale,
    ) -> Result<Self, AppError> {
        let get = |key: &str| params.get(key).map(|v| v.trim()).filter(|v| !v.is_empty());
        let search = get("q");
        if search.is_some_and(|q| q.chars().count() > MAX_SEARCH_CHARS || q.chars().any(char::is_control)) {
            return Err(AppError::bad_request(anyhow::anyhow!(
                "{}",
                t::search_invalid(locale, MAX_SEARCH_CHARS)
            )));
        }
        Ok(Self {
            search,
            label: get("label"),
            assignee: get("assignee"),
            milestone: get("milestone").and_then(|v| v.parse().ok()),
            me,
            only_mine: me.is_some() && get("mine") == Some("1"),
            unassigned: get("unassigned") == Some("1"),
        })
    }

    pub(super) fn is_active(&self) -> bool {
        self.search.is_some()
            || self.label.is_some()
            || self.assignee.is_some()
            || self.milestone.is_some()
            || self.only_mine
            || self.unassigned
    }

    pub(super) fn shows(&self, card: &CardRefDto, data: &CardData) -> bool {
        let facts = data.facts(card);
        let assignees = facts.assignees.unwrap_or_default();
        self.search
            .is_none_or(|q| facts.text.to_lowercase().contains(&q.to_lowercase()))
            && self.label.is_none_or(|l| facts.labels.iter().any(|x| x == l))
            && self.assignee.is_none_or(|a| assignees.iter().any(|x| x == a))
            && self.milestone.is_none_or(|m| facts.milestone == Some(m))
            && (!self.only_mine || assignees.iter().any(|x| Some(x.as_str()) == self.me))
            && (!self.unassigned || facts.assignees.is_some_and(<[String]>::is_empty))
    }

    /// The board with this filter and the two switches as given.
    fn link(&self, action: &str, only_mine: bool, unassigned: bool) -> String {
        let milestone = self.milestone.map(|m| m.to_string());
        let params = [
            ("q", self.search),
            ("label", self.label),
            ("milestone", milestone.as_deref()),
            ("assignee", self.assignee),
            ("mine", only_mine.then_some("1")),
            ("unassigned", unassigned.then_some("1")),
        ];
        let mut link = format!("{action}?view=board");
        for (key, value) in params {
            if let Some(value) = value {
                link = format!("{link}&{key}={}", url_encode(value));
            }
        }
        link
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
            form method="get" action=(action) class="board-toolbar" role="search" {
                input type="hidden" name="view" value="board";
                @if self.only_mine { input type="hidden" name="mine" value="1"; }
                @if self.unassigned { input type="hidden" name="unassigned" value="1"; }
                input type="search" name="q" maxlength=(MAX_SEARCH_CHARS) value=(self.search.unwrap_or(""))
                    placeholder=(t::search_placeholder(locale)) aria-label=(t::search_placeholder(locale));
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
                // The two switches exclude each other: a card of mine is
                // never unassigned.
                @if self.me.is_some() {
                    a class="board-chip" href=(self.link(action, !self.only_mine, false))
                        aria-current=[self.only_mine.then_some("true")] { (t::filter_mine(locale)) }
                }
                a class="board-chip" href=(self.link(action, false, !self.unassigned))
                    aria-current=[self.unassigned.then_some("true")] { (t::filter_unassigned(locale)) }
                @if self.is_active() {
                    span class="board-toolbar-spacer" {}
                    a href=(format!("{action}?view=board")) { (t::filter_clear(locale)) }
                }
            }
            @if self.is_active() {
                p class="muted" { (t::filter_active_hint(locale)) }
            }
        }
    }
}
