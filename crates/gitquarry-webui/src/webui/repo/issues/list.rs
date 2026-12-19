//! The `issues` view: the filtered, sorted list with its bulk-action form.

use super::fields::{self, FieldChoices, IssueField};
use super::{can_moderate_comments, state_label, status_badge_class, tracker_unavailable};
use crate::auth::web::login;
use crate::webui::repo::components::label_pill;
use crate::webui::{AppError, csrf_field, repo_link, tracker_client, url_encode};
use axum::http::HeaderMap;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{IssueStatus, IssueSummary, MilestoneStatus};
use maud::{Markup, PreEscaped, html};

/// Issues on one page of the list.
const PAGE_SIZE: usize = 25;

/// The filter value for "has none" on the label, assignee and milestone
/// filters, as on priority and kind.
const NONE: &str = "none";

/// The list's order. Every sort is stable over the newest-first listing, so
/// ties keep that order.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IssueSort {
    Newest,
    Oldest,
    /// Latest `updated_at` first.
    Updated,
    /// The repo's priority order, first highest (`fields::narrow_and_sort`).
    Priority,
}

impl IssueSort {
    /// `None` for a value the list doesn't offer, which the caller refuses.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "" | "newest" => Some(Self::Newest),
            "oldest" => Some(Self::Oldest),
            "updated" => Some(Self::Updated),
            "priority" => Some(Self::Priority),
            _ => None,
        }
    }

    fn param(self) -> &'static str {
        match self {
            Self::Newest => "newest",
            Self::Oldest => "oldest",
            Self::Updated => "updated",
            Self::Priority => "priority",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MilestoneFilter {
    /// Issues on no milestone.
    None,
    Number(u64),
}

/// The issue list's query string, validated by the caller.
#[derive(Clone, Copy)]
pub struct IssueListQuery<'a> {
    /// `"open"`/`"closed"`; anything else (including `"all"`) shows every
    /// issue.
    pub status: &'a str,
    pub q: Option<&'a str>,
    /// A priority id, or `"none"` for issues without one.
    pub priority: Option<&'a str>,
    /// A kind id, or `"none"` for issues without one.
    pub kind: Option<&'a str>,
    /// A label name, or `"none"` for issues with no label.
    pub label: Option<&'a str>,
    /// A username, or `"none"` for unassigned issues.
    pub assignee: Option<&'a str>,
    pub milestone: Option<MilestoneFilter>,
    pub author: Option<&'a str>,
    pub sort: IssueSort,
    /// 1-based. A page past the last shows the last one.
    pub page: usize,
}

impl IssueListQuery<'_> {
    /// The list's URL with `status` and `page` replaced and every other
    /// parameter kept, so a tab or a page link doesn't drop the filters.
    fn link(&self, repo_name: &str, status: &str, page: usize) -> String {
        let mut url = format!("/{}?view=issues&status={}", url_encode(repo_name), url_encode(status));
        for (key, value) in [
            ("q", self.q),
            ("priority", self.priority),
            ("kind", self.kind),
            ("label", self.label),
            ("assignee", self.assignee),
            ("author", self.author),
        ] {
            if let Some(value) = value {
                url.push_str(&format!("&{key}={}", url_encode(value)));
            }
        }
        match self.milestone {
            Some(MilestoneFilter::None) => url.push_str("&milestone=none"),
            Some(MilestoneFilter::Number(number)) => url.push_str(&format!("&milestone={number}")),
            None => {}
        }
        if self.sort != IssueSort::Newest {
            url.push_str(&format!("&sort={}", self.sort.param()));
        }
        if page > 1 {
            url.push_str(&format!("&page={page}"));
        }
        url
    }

    /// Whether anything besides the status tab narrows the list.
    fn filtered(&self) -> bool {
        self.q.is_some()
            || self.priority.is_some()
            || self.kind.is_some()
            || self.label.is_some()
            || self.assignee.is_some()
            || self.milestone.is_some()
            || self.author.is_some()
    }

    fn narrowed(&self) -> bool {
        self.status != "open" || self.filtered()
    }

    /// Whether `issue` passes the label, assignee, milestone and author
    /// filters.
    fn keeps(&self, issue: &IssueSummary) -> bool {
        let names = |list: &[String], filter: Option<&str>| match filter {
            None => true,
            Some(NONE) => list.is_empty(),
            Some(name) => list.iter().any(|n| n == name),
        };
        names(&issue.labels, self.label)
            && names(&issue.assignees, self.assignee)
            && match self.milestone {
                None => true,
                Some(MilestoneFilter::None) => issue.milestone.is_none(),
                Some(MilestoneFilter::Number(number)) => issue.milestone == Some(number),
            }
            && self.author.is_none_or(|author| issue.author == author)
    }
}

/// `status` is one of `"open"`/`"closed"`/`"all"`; an unrecognized value
/// behaves like `"all"` (see [`render_issues_list`]'s own filter). Each tab
/// carries how many issues it would list under the other filters.
fn status_tabs(repo_name: &str, query: &IssueListQuery<'_>, counts: [usize; 3], locale: Locale) -> Markup {
    let status = query.status;
    let tabs: Vec<(&str, String, String)> = [
        ("open", t::open_status(locale), counts[0]),
        ("closed", t::closed_status(locale), counts[1]),
        ("all", t::all_status_filter(locale), counts[2]),
    ]
    .into_iter()
    .map(|(id, label, count)| {
        (
            id,
            query.link(repo_name, id, 1),
            t::status_tab_count(locale, &label, count),
        )
    })
    .collect();
    html! {
        // `.subnav`: stacks directly under `page_chrome::project_subnav`'s
        // own row -- see that modifier's CSS doc comment. No hamburger
        // toggle (`tab_links`'s own `toggle: None`) -- only 3 entries,
        // already reads fine as a short always-visible stack on mobile.
        table class="tabs subnav" {
            tr {
                td { (crate::webui::tab_links(None, &tabs, status)) }
            }
        }
    }
}

/// `query.status` narrows to `"open"`/`"closed"`, anything else (including
/// `"all"`) shows every issue. `query.q`, when given, further keeps only
/// issues whose title or body contains it (case-insensitive). Every filter,
/// the sort and the page cut are applied here to the one full listing
/// tracker returns, rather than as loopback query parameters: tracker reads
/// every issue for a listing anyway, so filtering there would save only the
/// transfer. Only the shown page's authors are looked up for avatars.
pub async fn render_issues_list(
    ctx: &AppContext,
    target: &ResolvedRepo,
    repo_name: &str,
    query: &IssueListQuery<'_>,
    headers: &HeaderMap,
    locale: Locale,
) -> Result<String, AppError> {
    let IssueListQuery { status, q, .. } = *query;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let mut issues = tracker_client::list_issues(tracker, &target.uid, None).await?;
    let milestones = tracker_client::list_milestones(tracker, &target.uid).await?;
    let (config, _etag) = target.remote.get_repo_config().await?;
    if let Some(q) = q {
        let q_lower = q.to_ascii_lowercase();
        issues.retain(|issue| {
            issue.title.to_ascii_lowercase().contains(&q_lower) || issue.body.to_ascii_lowercase().contains(&q_lower)
        });
    }
    issues.retain(|issue| query.keeps(issue));
    let choices = FieldChoices::new(&config);
    fields::narrow_and_sort(&mut issues, query, &choices);
    // Counted before the status cut so each tab shows what it would list.
    let open_count = issues.iter().filter(|i| i.status == IssueStatus::Open).count();
    let counts = [open_count, issues.len() - open_count, issues.len()];
    match status {
        "open" => issues.retain(|issue| issue.status == IssueStatus::Open),
        "closed" => issues.retain(|issue| issue.status == IssueStatus::Closed),
        _ => {}
    }
    match query.sort {
        IssueSort::Oldest => issues.reverse(),
        IssueSort::Updated => issues.sort_by(|a, b| b.updated_at.cmp(&a.updated_at)),
        IssueSort::Newest | IssueSort::Priority => {}
    }

    let total = issues.len();
    let last_page = total.div_ceil(PAGE_SIZE).max(1);
    let page = query.page.clamp(1, last_page);
    let shown = &issues[(page - 1) * PAGE_SIZE..(page * PAGE_SIZE).min(total)];

    let avatars = gitquarry_core::auth::access::avatar_content_types(
        &ctx.backend(),
        &ctx.cipher,
        shown.iter().map(|issue| issue.author.clone()),
    )
    .await;
    let logged_in = login::current_user(ctx, headers).await.is_some();
    let can_bulk_manage = can_moderate_comments(ctx, headers, repo_name).await?;
    let no_matches_hint = match status {
        _ if !query.narrowed() => t::no_issues_yet_hint(locale),
        "open" if !query.filtered() => t::no_open_issues_hint(locale),
        "closed" if !query.filtered() => t::no_closed_issues_hint(locale),
        _ => t::no_matches_hint(locale),
    };
    let csrf_html = csrf_field(headers);
    let label_names: Vec<&str> = config.labels.iter().map(|label| label.name.as_str()).collect();
    let orphan_label = query.label.filter(|name| *name != NONE && !label_names.contains(name));
    let orphan_milestone = match query.milestone {
        Some(MilestoneFilter::Number(number)) if !milestones.iter().any(|m| m.number == number) => Some(number),
        _ => None,
    };
    let sorts = [
        (IssueSort::Newest, t::sort_newest_option(locale)),
        (IssueSort::Oldest, t::sort_oldest_option(locale)),
        (IssueSort::Updated, t::sort_updated_option(locale)),
        (IssueSort::Priority, t::sort_priority_option(locale)),
    ];
    let label_colors: std::collections::HashMap<&str, &str> = config
        .labels
        .iter()
        .map(|l| (l.name.as_str(), l.color.as_str()))
        .collect();
    let rows = |with_checkbox: bool| {
        html! {
            @if shown.is_empty() {
                tr { td colspan=(if with_checkbox { "5" } else { "4" }) { div class="empty-state" { div class="empty-state-title" { (no_matches_hint) } } } }
            }
            @for issue in shown {
                tr {
                    @if with_checkbox {
                        td { input type="checkbox" name="numbers" value=(issue.number); }
                    }
                    td { (issue.number) }
                    td {
                        a href=(repo_link(repo_name, "issue", "").number(issue.number).to_string()) { (issue.title) }
                        @for name in &issue.labels {
                            " " (label_pill(name, label_colors.get(name.as_str()).copied().unwrap_or("#999999")))
                        }
                        (choices.badges(issue, locale))
                    }
                    td { span class=(status_badge_class(issue.status)) { (state_label(issue, &config, locale)) } }
                    td { (crate::webui::identicon::account_avatar(&issue.author, avatars.get(&issue.author).map(String::as_str))) " " (issue.author) }
                }
            }
        }
    };

    Ok(html! {
        (status_tabs(repo_name, query, counts, locale))
        form method="get" action=(format!("/{}", url_encode(repo_name))) class="issue-filters" {
            input type="hidden" name="view" value="issues";
            input type="hidden" name="status" value=(status);
            input name="q" value=(q.unwrap_or("")) placeholder=(t::search_issues_placeholder(locale));
            (choices.filter_select(IssueField::Priority, query.priority, locale))
            (choices.filter_select(IssueField::Kind, query.kind, locale))
            select name="label" aria-label=(t::label_filter_label(locale)) {
                option value="" selected[query.label.is_none()] { (t::any_label_option(locale)) }
                option value=(NONE) selected[query.label == Some(NONE)] { (t::no_choice_option(locale)) }
                @for name in &label_names {
                    option value=(name) selected[query.label == Some(*name)] { (name) }
                }
                @if let Some(name) = orphan_label {
                    option value=(name) selected { (name) }
                }
            }
            select name="milestone" aria-label=(t::milestone_filter_label(locale)) {
                option value="" selected[query.milestone.is_none()] { (t::any_milestone_option(locale)) }
                option value=(NONE) selected[query.milestone == Some(MilestoneFilter::None)] { (t::no_choice_option(locale)) }
                @for milestone in &milestones {
                    option value=(milestone.number) selected[query.milestone == Some(MilestoneFilter::Number(milestone.number))] { (milestone.title) }
                }
                @if let Some(number) = orphan_milestone {
                    option value=(number) selected { (number) }
                }
            }
            input name="assignee" size="12" value=(query.assignee.unwrap_or("")) placeholder=(t::assignee_filter_placeholder(locale));
            input name="author" size="12" value=(query.author.unwrap_or("")) placeholder=(t::author_filter_placeholder(locale));
            select name="sort" aria-label=(t::sort_label(locale)) {
                @for (sort, label) in &sorts {
                    option value=(sort.param()) selected[query.sort == *sort] { (label) }
                }
            }
            button type="submit" { (t::search_button(locale)) }
        }
        p class="muted" id="issue-count" { (t::issue_count(locale, total)) }
        @if can_bulk_manage {
            form method="post" action="/_issues/bulk" {
                (PreEscaped(&csrf_html))
                input type="hidden" name="repo" value=(repo_name);
                div class="table-scroll" {
                table class="list" {
                    tr {
                        th {}
                        th { (t::number_column(locale)) } th { (t::title_column(locale)) } th { (t::status_column(locale)) } th { (t::author_column(locale)) }
                    }
                    (rows(true))
                }
                }
                @if !shown.is_empty() {
                    // One action per submit; the fields beside it are read
                    // only by the action that needs them.
                    p id="issue-bulk-actions" {
                        select name="action" {
                            option value="close" { (t::bulk_close_option(locale)) }
                            option value="reopen" { (t::bulk_reopen_option(locale)) }
                            option value="add_label" { (t::bulk_add_label_option(locale)) }
                            option value="remove_label" { (t::bulk_remove_label_option(locale)) }
                            option value="set_assignee" { (t::bulk_set_assignee_option(locale)) }
                            option value="set_milestone" { (t::bulk_set_milestone_option(locale)) }
                        }
                        " "
                        select name="label" aria-label=(t::label_filter_label(locale)) {
                            option value="" { "-" }
                            @for name in &label_names {
                                option value=(name) { (name) }
                            }
                        }
                        " "
                        input name="assignee" size="12" placeholder=(t::bulk_assignee_placeholder(locale));
                        " "
                        select name="milestone" aria-label=(t::milestone_filter_label(locale)) {
                            option value="" { (t::no_choice_option(locale)) }
                            @for milestone in milestones.iter().filter(|m| m.status == MilestoneStatus::Open) {
                                option value=(milestone.number) { (milestone.title) }
                            }
                        }
                        " "
                        button type="submit" { (t::bulk_apply_button(locale)) }
                    }
                }
            }
        } @else {
            div class="table-scroll" {
            table class="list" {
                tr { th { (t::number_column(locale)) } th { (t::title_column(locale)) } th { (t::status_column(locale)) } th { (t::author_column(locale)) } }
                (rows(false))
            }
            }
        }
        @if last_page > 1 {
            ul class="pagination" id="issue-pages" {
                @if page > 1 {
                    li class="page-item" { a href=(query.link(repo_name, status, page - 1)) { (t::previous_page_link(locale)) } }
                } @else {
                    li class="page-item disabled" { (t::previous_page_link(locale)) }
                }
                li class="page-item disabled" { (t::page_of(locale, page, last_page)) }
                @if page < last_page {
                    li class="page-item" { a href=(query.link(repo_name, status, page + 1)) { (t::next_page_link(locale)) } }
                } @else {
                    li class="page-item disabled" { (t::next_page_link(locale)) }
                }
            }
        }
        // `class="btn"` on a plain `<a>`, not `<button>`: this is a GET
        // navigation (a new page, not a mutation), so a real
        // `<button type="submit">` would need a whole `<form>` wrapper just
        // to look right -- styler's own `button, .btn {...}` selector
        // styles either element identically. No `milestones` cross-link
        // here anymore -- `page_chrome::project_subnav` (this tab's own
        // sub-nav, rendered above) already covers that.
        @if logged_in {
            p { a class="btn" href=(format!("/{}?view=new_issue", url_encode(repo_name))) { (t::new_issue_button(locale)) } }
        }
    }
    .into_string())
}
