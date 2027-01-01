//! One card: its title, labels, footer facts and the forms that act on it.

use super::state_name;
use crate::webui::PreEscaped;
use crate::webui::repo::components::label_pill;
use crate::webui::repo::issues::{FieldChoices, IssueField, PendingQuestions, confidential_badge};
use crate::webui::{identicon, repo_link};
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_core::storage::merge_requests::MergeRequestMeta;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::board as t;
use gitquarry_wire::MrStatus;
use gitquarry_wire::tracker::{BoardCardDto, CardRefDto, IssueStatus, IssueSummary, WorkflowState};
use maud::{Html, html};
use std::collections::HashMap;

/// Past this many, the rest are counted instead of drawn: a card is 17rem wide.
const MAX_AVATARS: usize = 3;

/// How much of a note names its menu.
const NAME_CHARS: usize = 40;

pub(super) enum MrCard {
    Found(Box<MergeRequestMeta>),
    Missing,
    /// It may well exist: the read failed.
    Unreadable,
}

/// Everything cards point at, read before any of them renders.
pub(super) struct CardData {
    /// A card whose issue is missing here is a broken reference or one of
    /// the `unreadable_issues`.
    pub(super) issues: HashMap<u64, IssueSummary>,
    pub(super) unreadable_issues: usize,
    pub(super) merge_requests: HashMap<u64, MrCard>,
    pub(super) pending: PendingQuestions,
}

/// What a card can be searched and filtered by.
pub(super) struct Facts<'a> {
    pub(super) text: String,
    pub(super) labels: &'a [String],
    /// `None` for a card that cannot be assigned at all.
    pub(super) assignees: Option<&'a [String]>,
    pub(super) milestone: Option<u64>,
}

impl CardData {
    pub(super) fn facts(&self, card: &CardRefDto) -> Facts<'_> {
        let bare = |text| Facts {
            text,
            labels: &[],
            assignees: None,
            milestone: None,
        };
        match card {
            CardRefDto::Issue(number) => self.issues.get(number).map_or_else(
                || bare(format!("#{number}")),
                |issue| Facts {
                    text: format!("#{number} {}", issue.title),
                    labels: &issue.labels,
                    assignees: Some(&issue.assignees),
                    milestone: issue.milestone,
                },
            ),
            CardRefDto::MergeRequest(number) => match self.merge_requests.get(number) {
                Some(MrCard::Found(mr)) => Facts {
                    text: format!("!{number} {}", mr.title),
                    labels: &mr.labels,
                    assignees: Some(&mr.assignees),
                    milestone: None,
                },
                _ => bare(format!("!{number}")),
            },
            CardRefDto::Note(text) => bare(text.clone()),
        }
    }
}

/// What every card of the page shares.
pub(super) struct BoardPage<'a> {
    pub(super) repo_name: &'a str,
    pub(super) config: &'a RepoConfig,
    pub(super) states: &'a [WorkflowState],
    pub(super) data: CardData,
    /// Username to uploaded avatar type, for the assignees that have one.
    pub(super) avatars: HashMap<String, String>,
    pub(super) column_names: Vec<&'a str>,
    pub(super) can_manage: bool,
    pub(super) can_drag: bool,
    pub(super) csrf_html: String,
    pub(super) locale: Locale,
}

/// The parts of a card that depend on what it points at.
struct Face<'a> {
    title: Html,
    /// What the card's menu is called, so that two of them sound different.
    name: String,
    /// Symbol, kind, and the number as the project writes it (`#N`, `!N`).
    key: Option<(&'static str, String, String)>,
    labels: &'a [String],
    badges: Html,
    estimate: Option<u32>,
    /// `None` for a card that cannot be assigned at all.
    assignees: Option<&'a [String]>,
}

impl<'a> Face<'a> {
    fn bare(name: String, title: Html) -> Self {
        Self {
            title,
            name,
            key: None,
            labels: &[],
            badges: html! {},
            estimate: None,
            assignees: None,
        }
    }
}

impl BoardPage<'_> {
    fn issue_face(&self, number: u64, bound: Option<&WorkflowState>) -> Face<'_> {
        let locale = self.locale;
        let Some(issue) = self.data.issues.get(&number) else {
            // Issues are never deleted, so with some of them damaged this is
            // one of those rather than a reference to nothing.
            let hint = if self.data.unreadable_issues > 0 {
                t::unreadable_issue_hint(locale, number)
            } else {
                t::broken_reference_hint(locale)
            };
            return Face::bare(format!("#{number}"), html! { em { (hint) } });
        };
        // The board never rewrites itself to follow an issue moved elsewhere
        // (issue page, `closes #N`), so a card in a bound column can disagree
        // with its issue; say so rather than pretend the column is the truth.
        let differs = bound.filter(|b| b.id != issue.state).map(|_| {
            self.states
                .iter()
                .find(|s| s.id == issue.state)
                .map_or_else(|| issue.state.clone(), |s| state_name(self.config, s, locale))
        });
        Face {
            title: html! {
                a href=(repo_link(self.repo_name, "issue", "").number(number).to_string()) { (issue.title) }
            },
            name: format!("#{number} {}", issue.title),
            key: Some(("●", t::card_kind_issue(locale), format!("#{number}"))),
            labels: &issue.labels,
            badges: html! {
                (confidential_badge(issue.confidential, locale))
                (self.data.pending.badge(number, locale))
                @if let Some(kind) = &issue.kind {
                    (FieldChoices::new(self.config).badge(IssueField::Kind, kind, locale))
                }
                @if issue.status == IssueStatus::Closed {
                    span class="badge" { (gitquarry_i18n::web::repo::issues::closed_status(locale)) }
                }
                @if let Some(state) = differs {
                    span class="badge warn" { (t::state_differs_badge(locale, &state)) }
                }
            },
            estimate: issue.estimate,
            assignees: Some(&issue.assignees),
        }
    }

    fn merge_request_face(&self, number: u64) -> Face<'_> {
        let locale = self.locale;
        match self.data.merge_requests.get(&number) {
            Some(MrCard::Found(mr)) => Face {
                title: html! {
                    a href=(repo_link(self.repo_name, "merge", "").number(number).to_string()) { (mr.title) }
                },
                name: format!("!{number} {}", mr.title),
                key: Some(("⇄", t::card_kind_merge_request(locale), format!("!{number}"))),
                labels: &mr.labels,
                badges: html! {
                    @if mr.status == MrStatus::Merged {
                        span class="badge" { (t::merged_badge(locale)) }
                    } @else if mr.status != MrStatus::Open {
                        span class="badge" { (t::closed_badge(locale)) }
                    } @else if mr.is_draft {
                        span class="badge warn" { (t::draft_badge(locale)) }
                    }
                },
                estimate: None,
                assignees: Some(&mr.assignees),
            },
            Some(MrCard::Unreadable) => Face::bare(
                format!("!{number}"),
                html! { em { (t::unreadable_merge_request_hint(locale, number)) } },
            ),
            Some(MrCard::Missing) | None => Face::bare(
                format!("!{number}"),
                html! { em { (t::broken_reference_hint(locale)) } },
            ),
        }
    }
}

fn assignees(page: &BoardPage<'_>, names: &[String]) -> Html {
    let locale = page.locale;
    html! {
        @if names.is_empty() {
            span class="board-unassigned" title=(t::unassigned_title(locale)) {
                span aria-hidden="true" { "–" }
                span class="sr-only" { (t::unassigned_title(locale)) }
            }
        }
        @for name in names.iter().take(MAX_AVATARS) {
            span class="board-assignee" title=(name) {
                (identicon::account_avatar(name, page.avatars.get(name).map(String::as_str)))
                span class="sr-only" { (name) }
            }
        }
        @if names.len() > MAX_AVATARS {
            span title=(names[MAX_AVATARS..].join(", ")) { "+" (names.len() - MAX_AVATARS) }
        }
    }
}

/// Where a card sits, which decides what its forms offer.
#[derive(Clone, Copy)]
pub(super) struct Place<'a> {
    pub(super) column: usize,
    /// The column's bound state, `None` when unbound or bound to a state the
    /// workflow no longer has.
    pub(super) bound: Option<&'a WorkflowState>,
}

pub(super) fn render_card(page: &BoardPage<'_>, card: &BoardCardDto, place: Place<'_>) -> Html {
    let face = match &card.card {
        CardRefDto::Issue(number) => page.issue_face(*number, place.bound),
        CardRefDto::MergeRequest(number) => page.merge_request_face(*number),
        CardRefDto::Note(text) => Face::bare(text.chars().take(NAME_CHARS).collect(), html! { (text) }),
    };
    html! {
        article class="board-card" draggable=[page.can_drag.then_some("true")] data-card-id=(card.id) {
            p class="board-card-title" { (face.title) }
            @if !face.labels.is_empty() {
                div class="board-card-labels" {
                    @for name in face.labels {
                        (label_pill(name, label_color(page.config, name)))
                    }
                }
            }
            @if face.key.is_some() {
                div class="board-card-foot" {
                    @if let Some((symbol, kind, number)) = &face.key {
                        span {
                            span aria-hidden="true" { (symbol) " " }
                            span class="sr-only" { (kind) " " }
                            (number)
                        }
                    }
                    (face.badges)
                    span class="board-card-spacer" {}
                    @if let Some(estimate) = face.estimate {
                        span class="board-estimate" title=(t::estimate_title(page.locale)) {
                            span class="sr-only" { (t::estimate_title(page.locale)) " " }
                            (estimate)
                        }
                    }
                    @if let Some(names) = face.assignees {
                        (assignees(page, names))
                    }
                }
            }
            @if page.can_manage {
                (card_menu(page, card.id, &face.name, place))
            }
        }
    }
}

fn label_color<'a>(config: &'a RepoConfig, name: &str) -> &'a str {
    config
        .labels
        .iter()
        .find(|label| label.name == name)
        .map_or("#999999", |label| label.color.as_str())
}

fn card_menu(page: &BoardPage<'_>, card_id: u64, name: &str, place: Place<'_>) -> Html {
    let BoardPage {
        repo_name,
        csrf_html,
        locale,
        ..
    } = page;
    let locale = *locale;
    let fields = html! {
        (PreEscaped(csrf_html))
        input type="hidden" name="repo" value=(repo_name);
        input type="hidden" name="card_id" value=(card_id);
    };
    html! {
        details class="board-menu" name="board-menu" {
            summary aria-label=(t::card_menu_label(locale, name)) { span aria-hidden="true" { "⋯" } }
            div class="board-menu-panel" {
                form method="post" action="/_board/move_up" class="board-menu-action" {
                    (fields)
                    button type="submit" aria-label=(t::move_card_up_label(locale)) { (t::move_card_up_label(locale)) }
                }
                form method="post" action="/_board/move_down" class="board-menu-action" {
                    (fields)
                    button type="submit" aria-label=(t::move_card_down_label(locale)) { (t::move_card_down_label(locale)) }
                }
                @if page.column_names.len() > 1 {
                    form method="post" action="/_board/move_to_column" class="board-menu-form" {
                        (fields)
                        select name="to_column" aria-label=(t::move_to_column_label(locale)) {
                            @for i in 0..page.column_names.len() {
                                @if i != place.column {
                                    option value=(i) { (page.column_names[i]) }
                                }
                            }
                        }
                        button type="submit" { (t::move_button(locale)) }
                    }
                }
                form method="post" action="/_board/remove_card" class="board-menu-action board-menu-danger" {
                    (fields)
                    button type="submit" { (t::remove_card_button(locale)) }
                }
            }
        }
    }
}
