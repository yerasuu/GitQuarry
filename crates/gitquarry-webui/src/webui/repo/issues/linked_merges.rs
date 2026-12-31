//! The merge requests of an issue page: those linked to it by hand, whose
//! links are edited on the merge request's own page.

use crate::webui::{repo_link, tracker_client};
use anyhow::Result;
use gitquarry_core::app::{AppContext, ResolvedRepo, TrackerLink};
use gitquarry_core::domain::merge_request::{self as mrs, ClosingBranches};
use gitquarry_core::storage::merge_requests::{MergeRequestMeta, MrStatus};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::{issues as t, merges as merges_t};
use gitquarry_wire::tracker::{CloseReasonDto, IssueSummary, Viewer};
use gitquarry_wire::without_contents;
use maud::{Html, html};

/// Nothing for an issue without any, and nothing but a log line when they
/// can't be read: the rest of the page doesn't depend on them.
pub(super) async fn render(
    ctx: &AppContext,
    tracker: &TrackerLink,
    target: &ResolvedRepo,
    viewer: &Viewer,
    issue: &IssueSummary,
    repo_name: &str,
    locale: Locale,
) -> Html {
    section(ctx, tracker, target, viewer, issue, repo_name, locale)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(target: "gitquarry_webui::webui::repo::issues", repo = %repo_name, issue = issue.number,
                error = %without_contents(&e), "could not load the merge requests linked to an issue");
            html! {}
        })
}

async fn section(
    ctx: &AppContext,
    tracker: &TrackerLink,
    target: &ResolvedRepo,
    viewer: &Viewer,
    issue: &IssueSummary,
    repo_name: &str,
    locale: Locale,
) -> Result<Html> {
    let links = tracker_client::linked_merge_requests(tracker, &target.uid, viewer, issue.number)
        .await?
        .unwrap_or_default();
    if links.is_empty() {
        return Ok(html! {});
    }
    let linked = mrs::linked(ctx, target, &links).await?;
    let closing = ClosingBranches::of(target).await?;
    Ok(html! {
        section id="issue-merges" {
            h3 class="subhead" { (t::linked_merges_heading(locale)) }
            ul class="subtasks" {
                @for (mr, closes) in &linked.items {
                    li class="subtask" {
                        a href=(repo_link(repo_name, "merge", "").number(mr.number).to_string()) { "!" (mr.number) " " (mr.title) }
                        " " span class=(super::super::merges::status_badge_class(mr.status)) { (super::super::merges::status_label(mr.status, locale)) }
                        @if let Some(effect) = effect(issue, mr, *closes && closing.contains(&mr.target_branch), locale) {
                            " " span class="muted" { (effect) }
                        }
                    }
                }
            }
            (super::super::components::unreadable_notice(linked.unreadable, merges_t::unreadable_merges_warning, locale))
        }
    })
}

/// What merging `mr` did to `issue` or, while open, will do; `None` for one
/// closed without merging.
fn effect(issue: &IssueSummary, mr: &MergeRequestMeta, closes: bool, locale: Locale) -> Option<String> {
    let answer = |yes: bool| {
        if yes {
            merges_t::linked_issue_yes(locale)
        } else {
            merges_t::linked_issue_no(locale)
        }
    };
    match mr.status {
        MrStatus::Open => Some(t::linked_merge_will_close(locale, &answer(closes))),
        MrStatus::Merged => {
            let closed =
                matches!(issue.close_reason, Some(CloseReasonDto::MergeRequest { number }) if number == mr.number);
            Some(t::linked_merge_closed(locale, &answer(closed)))
        }
        MrStatus::Closed => None,
    }
}
