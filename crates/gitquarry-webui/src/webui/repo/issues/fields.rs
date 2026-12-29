//! An issue's priority and kind as the issue views show, pick and filter
//! them, against the repo's effective lists.

use gitquarry_core::storage::entities::{IssueChoice, RepoConfig};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{IssueSummary, kind_nests_under};
use maud::{Html, html};
use std::borrow::Cow;

#[derive(Clone, Copy)]
pub(in crate::webui::repo) enum IssueField {
    Priority,
    Kind,
}

/// Both lists, resolved once per page rather than per row: a repo on the
/// defaults gets a fresh `Vec` from each `effective_*` call.
pub(in crate::webui::repo) struct FieldChoices<'a> {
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
        "epic" => t::kind_epic(locale),
        "feature" => t::kind_feature(locale),
        "task" => t::kind_task(locale),
        "issue" => t::kind_issue(locale),
        "bug" => t::kind_bug(locale),
        "subtask" => t::kind_subtask(locale),
        _ => return None,
    })
}

impl<'a> FieldChoices<'a> {
    pub(in crate::webui::repo) fn new(config: &'a RepoConfig) -> Self {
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

    /// [`kind_nests_under`] for this repo's kinds.
    pub(super) fn nests_under(&self, child: Option<&str>, parent: Option<&str>) -> bool {
        kind_nests_under(&self.kinds, child, parent)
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
    /// the issue already holds). `scope` prefixes the control's id, so the
    /// edit form and the sidebar picker on one page never share an id.
    pub(super) fn select(&self, field: IssueField, scope: &str, selected: Option<&str>, locale: Locale) -> Html {
        let (name, label) = match field {
            IssueField::Priority => ("priority", t::priority_label(locale)),
            IssueField::Kind => ("kind", t::kind_label(locale)),
        };
        let id_attr = format!("{scope}-{name}");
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

    /// The list filter's `<select>`: any, none, then each entry. A
    /// `selected` id not in the list (a stale link) is kept as an option so
    /// the form shows what is being filtered on.
    pub(super) fn filter_select(&self, field: IssueField, selected: Option<&str>, locale: Locale) -> Html {
        let (name, label, any) = match field {
            IssueField::Priority => ("priority", t::priority_label(locale), t::any_priority_option(locale)),
            IssueField::Kind => ("kind", t::kind_label(locale), t::any_kind_option(locale)),
        };
        let list = self.list(field);
        let orphan = selected.filter(|id| *id != NONE && !list.iter().any(|c| c.id == *id));
        html! {
            select name=(name) aria-label=(label) {
                option value="" selected[selected.is_none()] { (any) }
                option value=(NONE) selected[selected == Some(NONE)] { (t::no_choice_option(locale)) }
                @for c in list {
                    option value=(c.id) selected[selected == Some(c.id.as_str())] { (self.name(field, &c.id, locale)) }
                }
                @if let Some(id) = orphan {
                    option value=(id) selected { (id) }
                }
            }
        }
    }

    /// One entry as the badge the issue views show it in.
    pub(in crate::webui::repo) fn badge(&self, field: IssueField, id: &str, locale: Locale) -> Html {
        let (class, title) = match field {
            IssueField::Priority => ("badge warn issue-priority", t::priority_label(locale)),
            IssueField::Kind => ("badge info issue-kind", t::kind_label(locale)),
        };
        html! { span class=(class) title=(title) { (self.name(field, id, locale)) } }
    }

    /// Priority and kind badges, each preceded by a space, or nothing for
    /// an issue with neither.
    pub(super) fn badges(&self, issue: &IssueSummary, locale: Locale) -> Html {
        html! {
            @if let Some(id) = &issue.priority {
                " " (self.badge(IssueField::Priority, id, locale))
            }
            @if let Some(id) = &issue.kind {
                " " (self.badge(IssueField::Kind, id, locale))
            }
        }
    }
}

/// A form's `priority`/`kind` value: the empty "none" option is `None`.
pub(super) fn submitted(raw: &str) -> Option<&str> {
    Some(raw.trim()).filter(|v| !v.is_empty())
}

/// The filter value for "no priority/kind"; `validate_issue_choice_id`
/// keeps it from ever being a real id.
pub(super) const NONE: &str = "none";
