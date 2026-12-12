//! An issue's priority and kind as the issue views show, pick and filter
//! them, against the repo's effective lists.

use gitquarry_core::storage::entities::{IssueChoice, RepoConfig};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::IssueSummary;
use maud::{Markup, html};
use std::borrow::Cow;

#[derive(Clone, Copy)]
pub(super) enum IssueField {
    Priority,
    Kind,
}

/// Both lists, resolved once per page rather than per row: a repo on the
/// defaults gets a fresh `Vec` from each `effective_*` call.
pub(super) struct FieldChoices<'a> {
    priorities: Cow<'a, [IssueChoice]>,
    kinds: Cow<'a, [IssueChoice]>,
    priorities_default: bool,
    kinds_default: bool,
}

/// A built-in entry's localized name. Only used while the repo is on the
/// defaults, whose stored names are English; once a repo saves its own list
/// the names it typed are shown as typed.
fn default_name(id: &str, locale: Locale) -> Option<String> {
    Some(match id {
        "urgent" => t::priority_urgent(locale),
        "high" => t::priority_high(locale),
        "medium" => t::priority_medium(locale),
        "low" => t::priority_low(locale),
        "bug" => t::kind_bug(locale),
        "feature" => t::kind_feature(locale),
        "task" => t::kind_task(locale),
        _ => return None,
    })
}

impl<'a> FieldChoices<'a> {
    pub(super) fn new(config: &'a RepoConfig) -> Self {
        Self {
            priorities: config.effective_issue_priorities(),
            kinds: config.effective_issue_kinds(),
            priorities_default: config.issue_priorities.is_empty(),
            kinds_default: config.issue_kinds.is_empty(),
        }
    }

    pub(super) fn list(&self, field: IssueField) -> &[IssueChoice] {
        match field {
            IssueField::Priority => &self.priorities,
            IssueField::Kind => &self.kinds,
        }
    }

    /// The entry's name, or the bare id of one removed from the list since
    /// the issue took it.
    fn name(&self, field: IssueField, id: &str, locale: Locale) -> String {
        let is_default = match field {
            IssueField::Priority => self.priorities_default,
            IssueField::Kind => self.kinds_default,
        };
        if is_default && let Some(name) = default_name(id, locale) {
            return name;
        }
        self.list(field)
            .iter()
            .find(|c| c.id == id)
            .map_or_else(|| id.to_string(), |c| c.name.clone())
    }

    /// A labelled `<select>` named `priority`/`kind`, with an empty "none"
    /// option first. A `selected` id no longer in the list stays as an extra
    /// option so saving the form unchanged keeps it (tracker accepts an id
    /// the issue already holds).
    pub(super) fn select(&self, field: IssueField, selected: Option<&str>, locale: Locale) -> Markup {
        let (name, id_attr, label) = match field {
            IssueField::Priority => ("priority", "issue-priority", t::priority_label(locale)),
            IssueField::Kind => ("kind", "issue-kind", t::kind_label(locale)),
        };
        let list = self.list(field);
        let orphan = selected.filter(|id| !list.iter().any(|c| c.id == *id));
        html! {
            div class="field" {
                label for=(id_attr) { (label) }
                select id=(id_attr) name=(name) {
                    option value="" selected[selected.is_none()] { (t::no_choice_option(locale)) }
                    @for c in list {
                        option value=(c.id) selected[selected == Some(c.id.as_str())] { (self.name(field, &c.id, locale)) }
                    }
                    @if let Some(id) = orphan {
                        option value=(id) selected { (id) }
                    }
                }
            }
        }
    }

    /// Priority and kind badges, each preceded by a space, or nothing for
    /// an issue with neither.
    pub(super) fn badges(&self, issue: &IssueSummary, locale: Locale) -> Markup {
        html! {
            @if let Some(id) = &issue.priority {
                " " span class="badge warn issue-priority" title=(t::priority_label(locale)) { (self.name(IssueField::Priority, id, locale)) }
            }
            @if let Some(id) = &issue.kind {
                " " span class="badge info issue-kind" title=(t::kind_label(locale)) { (self.name(IssueField::Kind, id, locale)) }
            }
        }
    }
}

/// A form's `priority`/`kind` value: the empty "none" option is `None`.
pub(super) fn submitted(raw: &str) -> Option<&str> {
    Some(raw.trim()).filter(|v| !v.is_empty())
}
