//! `?view=milestone&number=N`: one milestone with its description, progress
//! and the issues on it, split into open and closed tabs.

use super::progress::{render_dates, render_progress};
use super::{render_description, tracker_unavailable};
use crate::webui::{AppError, repo_link, tracker_client};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::milestones as t;
use gitquarry_wire::tracker::{IssueStatus, MilestoneStatus};
use maud::{PreEscaped, html};

pub async fn render_milestone_detail(
    ctx: &AppContext,
    target: &ResolvedRepo,
    repo_name: &str,
    number: u64,
    show_closed: bool,
    locale: Locale,
) -> Result<String, AppError> {
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    // The reconciled listing recomputes the counters from the issues, so the
    // bar agrees with the tabs below it; a plain `get` returns the stored ones.
    let milestones = tracker_client::list_milestones_reconciled(tracker, &target.uid).await?;
    let Some(milestone) = milestones.into_iter().find(|m| m.number == number) else {
        return Err(AppError::not_found(anyhow::anyhow!(
            "{}",
            t::milestone_not_found(locale, number)
        )));
    };
    let issues: Vec<_> = tracker_client::issues_in_milestone(tracker, &target.uid, number)
        .await?
        .into_iter()
        .filter(|issue| issue.milestone == Some(number))
        .collect();
    let (open, closed): (Vec<_>, Vec<_>) = issues.iter().partition(|issue| issue.status == IssueStatus::Open);
    let description = render_description(ctx, target, repo_name, &milestone.description).await;
    let link = |closed: bool| {
        let mut url = repo_link(repo_name, "milestone", "").number(number).to_string();
        if closed {
            url.push_str("&status=closed");
        }
        url
    };
    let tabs = [
        ("open", link(false), t::open_issues_tab(locale, open.len() as u32)),
        ("closed", link(true), t::closed_issues_tab(locale, closed.len() as u32)),
    ];
    let shown = if show_closed { &closed } else { &open };
    let empty_hint = if show_closed {
        t::no_closed_issues_hint(locale)
    } else {
        t::no_open_issues_hint(locale)
    };

    Ok(html! {
        p { a href=(repo_link(repo_name, "milestones", "").to_string()) { (t::back_to_milestones(locale)) } }
        h2 class="tracker-title" id="milestone-title" {
            "#" (milestone.number) " " (milestone.title) " "
            span class=(if milestone.status == MilestoneStatus::Open { "badge ok" } else { "badge" }) {
                @if milestone.status == MilestoneStatus::Open { (t::status_open(locale)) } @else { (t::status_closed(locale)) }
            }
        }
        (render_dates(&milestone, locale))
        (render_progress(&milestone, locale))
        @if !milestone.description.is_empty() {
            div class="readme" { (PreEscaped(description)) }
        }
        table class="tabs subnav" {
            tr { td { (crate::webui::tab_links(None, &tabs, if show_closed { "closed" } else { "open" })) } }
        }
        div class="table-scroll" {
        table id="milestone-issues" class="issue-rows" {
            tr {
                th scope="col" { (t::issues_number_column(locale)) }
                th scope="col" { (t::issues_title_column(locale)) }
                th scope="col" { (t::issues_author_column(locale)) }
            }
            @if shown.is_empty() {
                tr { td colspan="3" { div class="empty-state" { div class="empty-state-title" { (empty_hint) } } } }
            }
            @for issue in shown {
                tr {
                    td { (issue.number) }
                    td { a href=(repo_link(repo_name, "issue", "").number(issue.number).to_string()) { (issue.title) } }
                    td { (issue.author) }
                }
            }
        }
        }
    }
    .into_string())
}
