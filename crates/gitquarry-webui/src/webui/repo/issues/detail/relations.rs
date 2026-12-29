//! The issue's links to others: the warnings above the description, the list
//! of them, and the forms that change them.

use super::super::fields::FieldChoices;
use super::super::status_badge_class;
use super::super::status_label;
use crate::webui::PreEscaped;
use crate::webui::flash::kept;
use crate::webui::repo::components::unreadable_notice;
use crate::webui::repo_link;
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

/// The numbers of `refs`, plus those of the issue's own `stored` list that
/// `refs` lacks when some issues are `unreadable`: saving the form without a
/// damaged one would unlink it.
fn number_list(refs: &[IssueRefDto], stored: &[u64], unreadable: usize) -> String {
    let unlisted = stored
        .iter()
        .filter(|number| unreadable > 0 && !refs.iter().any(|issue| issue.number == **number));
    let mut list = String::new();
    for number in refs.iter().map(|issue| &issue.number).chain(unlisted) {
        if !list.is_empty() {
            list.push_str(", ");
        }
        list.push_str(&number.to_string());
    }
    list
}

/// Prefilled from [`IssueRelationsDto`], not the issue's own stored lists,
/// so it shows both sides of a one-sided pair and saving it unchanged
/// finishes that pair (`gitquarry_tracker::domain::issue::edit_relations`).
/// The estimate, picked in the side column, is sent back unchanged because
/// the handler reads a missing one as "clear it".
fn render_relations_form(
    issue: &IssueSummary,
    relations: &IssueRelationsDto,
    repo_name: &str,
    csrf_html: &str,
    locale: Locale,
) -> Html {
    html! {
        form method="post" action="/_issues/relations" {
            (PreEscaped(csrf_html))
            input type="hidden" name="repo" value=(repo_name);
            input type="hidden" name="number" value=(issue.number);
            input type="hidden" name="estimate" value=(kept("estimate").unwrap_or_else(|| issue.estimate.map(|n| n.to_string()).unwrap_or_default()));
            div class="field" {
                label for="issue-parent" { (t::parent_label(locale)) }
                input id="issue-parent" name="parent" size="10" value=(kept("parent").unwrap_or_else(|| issue.parent.map(|n| n.to_string()).unwrap_or_default())) placeholder=(t::parent_placeholder(locale));
            }
            div class="field" {
                label for="issue-blocked-by" { (t::blocked_by_label(locale)) }
                input id="issue-blocked-by" name="blocked_by" size="40" value=(kept("blocked_by").unwrap_or_else(|| number_list(&relations.blocked_by, &issue.blocked_by, relations.unreadable))) placeholder=(t::issue_numbers_placeholder(locale));
            }
            div class="field" {
                label for="issue-blocks" { (t::blocks_label(locale)) }
                input id="issue-blocks" name="blocks" size="40" value=(kept("blocks").unwrap_or_else(|| number_list(&relations.blocks, &issue.blocks, relations.unreadable))) placeholder=(t::issue_numbers_placeholder(locale));
            }
            p { button type="submit" { (t::save_button(locale)) } }
        }
    }
}

/// `was` carries what the form was rendered with, so saving it sends only what
/// its reader changed: a link made meanwhile, or one to an issue that can't be
/// read and so isn't listed, stays.
fn render_related_form(
    issue: &IssueSummary,
    relations: &IssueRelationsDto,
    repo_name: &str,
    csrf_html: &str,
    locale: Locale,
) -> Html {
    let related = number_list(&relations.related, &[], 0);
    html! {
        form method="post" action="/_issues/related" id="issue-related" {
            (PreEscaped(csrf_html))
            input type="hidden" name="repo" value=(repo_name);
            input type="hidden" name="number" value=(issue.number);
            input type="hidden" name="was" value=(related);
            div class="field" {
                label for="issue-related-numbers" { (t::related_label(locale)) }
                input id="issue-related-numbers" name="related" size="40" value=(kept("related").unwrap_or_else(|| related.clone())) placeholder=(t::issue_numbers_placeholder(locale));
            }
            p { button type="submit" { (t::save_button(locale)) } }
        }
    }
}

/// One row per link, then the forms, folded away unless a refused save left
/// something typed in them. Nothing for an issue with no links whose reader
/// can't make one.
pub(super) fn render_section(
    issue: &IssueSummary,
    relations: &IssueRelationsDto,
    can_manage: bool,
    repo_name: &str,
    csrf_html: &str,
    locale: Locale,
) -> Html {
    let link = |number: u64| repo_link(repo_name, "issue", "").number(number).to_string();
    let parent = issue.parent.map(|number| {
        (
            number,
            relations.ancestors.last().filter(|parent| parent.number == number),
        )
    });
    let links: [(&str, String, &[IssueRefDto]); 3] = [
        (
            "relation-blocked-by",
            t::blocked_by_label(locale),
            &relations.blocked_by,
        ),
        ("relation-blocks", t::blocks_label(locale), &relations.blocks),
        ("relation-related", t::related_label(locale), &relations.related),
    ];
    let any = parent.is_some() || links.iter().any(|(_, _, refs)| !refs.is_empty());
    let mentioned = !relations.mentioned_in.issues.is_empty() || relations.mentioned_in.partial;
    let refused = ["parent", "blocked_by", "blocks", "related"]
        .iter()
        .any(|name| kept(name).is_some());
    html! {
        @if any || mentioned || can_manage {
            section class="issue-relations" {
                h3 class="subhead" id="issue-relations" { (t::relations_heading(locale)) }
                @if any {
                    ul class="relations" {
                        @if let Some((number, known)) = parent {
                            li class="relation relation-parent" {
                                span class="relation-kind" { (t::parent_label(locale)) }
                                @match known {
                                    Some(known) => {
                                        a href=(link(number)) { "#" (number) " " (known.title) }
                                        " " span class=(status_badge_class(known.status)) { (status_label(known.status, locale)) }
                                    }
                                    None => a href=(link(number)) { "#" (number) },
                                }
                            }
                        }
                        @for (class, label, refs) in &links {
                            @for other in refs.iter() {
                                li class=(format!("relation {class}")) {
                                    span class="relation-kind" { (label) }
                                    a href=(link(other.number)) { "#" (other.number) " " (other.title) }
                                    " " span class=(status_badge_class(other.status)) { (status_label(other.status, locale)) }
                                }
                            }
                        }
                    }
                } @else if !mentioned {
                    p class="muted" { (t::sidebar_relations_none(locale)) }
                }
                (render_mentioned_in(&relations.mentioned_in, repo_name, locale))
                @if can_manage {
                    details class="relations-edit" open[refused] {
                        summary { (t::sidebar_edit_relations(locale)) }
                        (render_relations_form(issue, relations, repo_name, csrf_html, locale))
                        (render_related_form(issue, relations, repo_name, csrf_html, locale))
                    }
                }
            }
        }
    }
}
