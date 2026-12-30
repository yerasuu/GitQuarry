//! An issue's priority and kind as the issue views show, pick and filter
//! them, against the repo's effective lists.

use gitquarry_core::storage::entities::{IssueChoice, RepoConfig};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::kind_nests_under;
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

    fn kinds_under(&self, parent: Option<&str>) -> impl Iterator<Item = &IssueChoice> {
        self.kinds
            .iter()
            .filter(move |kind| self.nests_under(Some(&kind.id), parent))
    }

    /// Whether some kind of the repo may hang under an issue of kind `parent`.
    pub(super) fn has_kind_under(&self, parent: Option<&str>) -> bool {
        self.kinds_under(parent).next().is_some()
    }

    /// The highest level below `parent`'s; `None` when `parent` has no level.
    pub(super) fn default_under<'b>(&'b self, parent: Option<&'b str>) -> Option<&'b str> {
        let parent_has_level = self
            .kinds
            .iter()
            .any(|kind| Some(kind.id.as_str()) == parent && kind.level.is_some());
        self.kinds_under(parent)
            .filter(|kind| parent_has_level && kind.level.is_some())
            .min_by_key(|kind| kind.level)
            .map(|kind| kind.id.as_str())
    }

    /// The kinds that may hang under an issue of kind `parent`, as a `<select>`
    /// named `kind`, starting on [`Self::default_under`] or "none".
    pub(super) fn select_under(&self, parent: Option<&str>, locale: Locale) -> Html {
        let selected = self.default_under(parent);
        html! {
            select name="kind" aria-label=(t::kind_label(locale)) {
                option value="" selected[selected.is_none()] { (t::no_choice_option(locale)) }
                @for kind in self.kinds_under(parent) {
                    option value=(kind.id) selected[selected == Some(kind.id.as_str())] { (self.name(IssueField::Kind, &kind.id, locale)) }
                }
            }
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
    /// the issue already holds). `scope` prefixes the control's id, so the
    /// new-issue form and the sidebar picker never share an id.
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

    /// The bulk form's `<select>` named `priority`/`kind`: "none", which
    /// clears the field, then each entry.
    pub(super) fn bulk_select(&self, field: IssueField, locale: Locale) -> Html {
        let (name, label) = match field {
            IssueField::Priority => ("priority", t::priority_label(locale)),
            IssueField::Kind => ("kind", t::kind_label(locale)),
        };
        html! {
            select name=(name) aria-label=(label) {
                option value="" { (t::no_choice_option(locale)) }
                @for c in self.list(field) {
                    option value=(c.id) { (self.name(field, &c.id, locale)) }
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
}

/// A form's `priority`/`kind` value: the empty "none" option is `None`.
pub(super) fn submitted(raw: &str) -> Option<&str> {
    Some(raw.trim()).filter(|v| !v.is_empty())
}

/// The filter value for "no priority/kind"; `validate_issue_choice_id`
/// keeps it from ever being a real id.
pub(super) const NONE: &str = "none";
