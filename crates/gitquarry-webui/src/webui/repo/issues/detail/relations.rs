//! The issue's links to others: the warnings above the description, and the
//! list of them with the controls that change it.

use super::super::confidential_badge;
use super::super::fields::FieldChoices;
use super::super::handlers::LinkKind;
use super::super::status_badge_class;
use super::super::status_label;
use crate::webui::flash::kept;
use crate::webui::repo::components::unreadable_notice;
use crate::webui::{PreEscaped, icons, repo_link};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{IssueRefDto, IssueRefsDto, IssueRelationsDto, IssueStatus, IssueSummary};
use maud::{Html, html};

/// `#N title (status)` links, comma-separated.
fn issue_ref_links<'a>(refs: impl IntoIterator<Item = &'a IssueRefDto>, repo_name: &str, locale: Locale) -> Html {
    html! {
        @for (i, issue) in refs.into_iter().enumerate() {
            @if i > 0 { ", " }
            a href=(repo_link(repo_name, "issue", "").number(issue.number).to_string()) { "#" (issue.number) " " (issue.title) }
            (confidential_badge(issue.confidential, locale))
            " (" (status_label(issue.status, locale)) ")"
        }
    }
}

/// Mirrors tracker's own scan cap (`domain::issue::mentions`), only to
/// word the partial notice; tracker decides when the list is partial.
const MENTION_SCAN_CAP: usize = 500;

/// The issues mentioning an issue or merge request, for both detail pages.
pub(in crate::webui::repo) fn render_mentioned_in(refs: &IssueRefsDto, repo_name: &str, locale: Locale) -> Html {
    html! {
        @if !refs.issues.is_empty() || refs.partial {
            p class="muted" id="mentioned-in" {
                (t::mentioned_in_label(locale)) ": " (issue_ref_links(&refs.issues, repo_name, locale))
                @if refs.partial { " " (t::mentions_partial_hint(locale, MENTION_SCAN_CAP)) }
            }
        }
    }
}

/// Names the parent and children that the levels of the kinds don't allow.
/// Tracker refuses making such a pair but keeps the ones stored before the
/// levels, or that two edits at once made.
fn render_level_mismatch(
    issue: &IssueSummary,
    relations: &IssueRelationsDto,
    choices: &FieldChoices<'_>,
    repo_name: &str,
    locale: Locale,
) -> Html {
    let own = issue.kind.as_deref();
    let parent = relations
        .ancestors
        .last()
        .filter(|parent| issue.parent == Some(parent.number) && !choices.nests_under(own, parent.kind.as_deref()));
    let children = relations
        .children
        .issues
        .iter()
        .filter(|child| !choices.nests_under(child.kind.as_deref(), own));
    let misplaced: Vec<&IssueRefDto> = parent.into_iter().chain(children).collect();
    html! {
        @if !misplaced.is_empty() {
            div class="alert alert-warn" id="issue-level-mismatch" {
                span class="alert-body" { (t::level_mismatch_banner(locale)) " " (issue_ref_links(misplaced, repo_name, locale)) }
            }
        }
    }
}

/// The warnings, among them the blockers still open: each blocker's state is
/// read at render time, so closing one clears it with no write to the blocked
/// issue.
pub(super) fn render_alerts(
    issue: &IssueSummary,
    relations: &IssueRelationsDto,
    choices: &FieldChoices<'_>,
    repo_name: &str,
    locale: Locale,
) -> Html {
    let open_blockers: Vec<&IssueRefDto> = relations
        .blocked_by
        .iter()
        .filter(|blocker| blocker.status == IssueStatus::Open)
        .collect();
    html! {
        (unreadable_notice(relations.unreadable, t::unreadable_links_warning, locale))
        @if !open_blockers.is_empty() {
            div class="alert alert-warn" id="issue-blocked" {
                span class="alert-body" { (t::blocked_banner(locale)) " " (issue_ref_links(open_blockers, repo_name, locale)) }
            }
        }
        (render_level_mismatch(issue, relations, choices, repo_name, locale))
    }
}

/// The select and the field of the one form that makes a link, refilled after
/// a refused save.
fn render_add_form(issue: &IssueSummary, repo_name: &str, csrf_html: &str, locale: Locale) -> Html {
    let chosen = kept("kind");
    html! {
        form method="post" action="/_issues/relations/add" {
            (PreEscaped(csrf_html))
            input type="hidden" name="repo" value=(repo_name);
            input type="hidden" name="number" value=(issue.number);
            label class="sr-only" for="relation-add-kind" { (t::relation_kind_label(locale)) }
            select id="relation-add-kind" name="kind" {
                @for kind in LinkKind::ALL {
                    option value=(kind.value()) selected[chosen.as_deref() == Some(kind.value())] { (kind.label(locale)) }
                }
            }
            label class="sr-only" for="relation-add-issue" { (t::relation_issue_label(locale)) }
            input type="text" id="relation-add-issue" name="other" size="12" value=[kept("other")] required placeholder=(t::relation_issue_placeholder(locale))
                data-suggest-issues="/_issues/suggest" data-suggest-exclude=(issue.number) data-repo=(repo_name);
            button type="submit" { (t::relation_add_button(locale)) }
        }
    }
}

/// One row per link, each with its remove button, and the add row under them.
/// Nothing for an issue with no links whose reader can't make one.
pub(super) fn render_section(
    issue: &IssueSummary,
    relations: &IssueRelationsDto,
    can_manage: bool,
    repo_name: &str,
    csrf_html: &str,
    locale: Locale,
) -> Html {
    // The parent leads the list although the add form offers it last.
    let links: Vec<(LinkKind, u64, Option<&IssueRefDto>)> = std::iter::once(LinkKind::Parent)
        .chain(LinkKind::ALL.into_iter().filter(|kind| *kind != LinkKind::Parent))
        .flat_map(|kind| {
            let linked = kind.linked(issue, relations).into_iter();
            linked.map(move |(number, known)| (kind, number, known))
        })
        .collect();
    let mentioned = !relations.mentioned_in.issues.is_empty() || relations.mentioned_in.partial;
    html! {
        @if !links.is_empty() || mentioned || can_manage {
            section class="issue-relations" {
                h3 class="subhead" id="issue-relations" { (t::relations_heading(locale)) }
                @if !links.is_empty() || can_manage {
                    ul class="relations" {
                        @for (kind, number, known) in &links {
                            li class=(format!("relation relation-{}", kind.value().replace('_', "-"))) {
                                span class="relation-kind" { (kind.label(locale)) }
                                span class="relation-title" {
                                    a href=(repo_link(repo_name, "issue", "").number(*number).to_string()) {
                                        "#" (number)
                                        @if let Some(known) = known { " " (known.title) }
                                    }
                                    @if let Some(known) = known { (confidential_badge(known.confidential, locale)) }
                                }
                                @if let Some(known) = known {
                                    span class=(status_badge_class(known.status)) { (status_label(known.status, locale)) }
                                }
                                @if can_manage {
                                    form method="post" action="/_issues/relations/remove" class="relation-remove" {
                                        (PreEscaped(csrf_html))
                                        input type="hidden" name="repo" value=(repo_name);
                                        input type="hidden" name="number" value=(issue.number);
                                        input type="hidden" name="kind" value=(kind.value());
                                        input type="hidden" name="other" value=(number);
                                        button type="submit" class="secondary comment-action" title=(t::relation_remove_button(locale, *number)) {
                                            (icons::cross())
                                            span class="sr-only" { (t::relation_remove_button(locale, *number)) }
                                        }
                                    }
                                }
                            }
                        }
                        @if can_manage {
                            li class="relation relation-add" { (render_add_form(issue, repo_name, csrf_html, locale)) }
                        }
                    }
                }
                (render_mentioned_in(&relations.mentioned_in, repo_name, locale))
            }
        }
    }
}
