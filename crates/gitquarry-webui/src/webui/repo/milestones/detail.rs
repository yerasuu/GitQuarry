//! `?view=milestone&number=N`: one milestone with its description, progress
//! and the issues on it, split into open and closed tabs.

use super::progress::{render_dates, render_progress, render_time};
use super::{render_description, tracker_unavailable};
use crate::webui::PreEscaped;
use crate::webui::repo::components::unreadable_notice;
use crate::webui::repo::issues::confidential_badge;
use crate::webui::{AppError, repo_link, tracker_client};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as issues_t;
use gitquarry_i18n::web::repo::milestones as t;
use gitquarry_wire::tracker::{IssueStatus, MilestoneStatus, Viewer};
use gitquarry_wire::without_contents;
use maud::html;

pub async fn render_milestone_detail(
    ctx: &AppContext,
    target: &ResolvedRepo,
    viewer: &Viewer,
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
    let listed = tracker_client::list_milestones_reconciled(tracker, &target.uid, viewer).await?;
    let milestone = match listed.items.into_iter().find(|m| m.number == number) {
        // It may be one the listing left out; reading it alone fails then,
        // where a 404 would say it doesn't exist.
        None if listed.unreadable > 0 => tracker_client::get_milestone(tracker, &target.uid, viewer, number).await?,
        found => found,
    };
    let Some(milestone) = milestone else {
        return Err(AppError::not_found(anyhow::anyhow!(
            "{}",
            t::milestone_not_found(locale, number)
        )));
    };
    // Not for anonymous visitors: adding it up reads every entry of the issues of
    // every milestone, which is too much to let anybody ask for without an account.
    // Apart from the listing, so that an entry that can't be read costs this alone.
    let time = match viewer.uid() {
        Some(_) => match tracker_client::get_milestone_with_time(tracker, &target.uid, viewer, number).await {
            Ok(found) => found.and_then(|found| found.time),
            Err(err) => {
                tracing::warn!(target: "gitquarry_webui::webui::repo::milestones", repo = %repo_name,
                    milestone = number, error = %without_contents(&err), "could not add up the time of the milestone");
                None
            }
        },
        None => None,
    };
    let on_it = tracker_client::issues_in_milestone(tracker, &target.uid, viewer, number).await?;
    let issues: Vec<_> = on_it
        .items
        .into_iter()
        .filter(|issue| issue.milestone == Some(number))
        .collect();
    let (open, closed): (Vec<_>, Vec<_>) = issues.iter().partition(|issue| issue.status == IssueStatus::Open);
    let description = render_description(ctx, target, viewer, repo_name, &milestone.description).await;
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
        @if let Some(time) = time {
            (render_time(time, locale))
        }
        @if !milestone.description.is_empty() {
            div class="readme" { (PreEscaped(description)) }
        }
        table class="tabs subnav" {
            tr { td { (crate::webui::tab_links(None, &tabs, if show_closed { "closed" } else { "open" })) } }
        }
        (unreadable_notice(on_it.unreadable, issues_t::unreadable_issues_warning, locale))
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
                    td { a href=(repo_link(repo_name, "issue", "").number(issue.number).to_string()) { (issue.title) } (confidential_badge(issue.confidential, locale)) }
                    td { (issue.author) }
                }
            }
        }
        }
    }
    .into_string())
}
