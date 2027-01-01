//! The `issues` view: status tabs, the filter toolbar, pinned issues and the
//! filtered, sorted table with its bulk-action form.

use super::TaskDialog;
use super::fields::{FieldChoices, IssueField};
use super::pending::PendingQuestions;
use super::{can_moderate_comments, tracker_unavailable};
use crate::auth::web::login;
use crate::webui::PreEscaped;
use crate::webui::repo::components::unreadable_notice;
use crate::webui::{AppError, csrf_field, repo_link, tracker_client, url_encode};
use axum::http::HeaderMap;
use bulk_bar::bulk_bar;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_i18n::web::repo::milestones as milestones_t;
use gitquarry_i18n::web::repo::questions as questions_t;
use gitquarry_wire::tracker::{IssueStatus, MilestoneStatus};
use maud::{Html, html};
pub use query::IssueListQuery;
use query::{IssueSort, MilestoneFilter, NONE, PAGE_SIZE};
use table::IssueTable;
use toolbar::Toolbar;

mod bulk_bar;
mod query;
mod table;
mod toolbar;

/// `status` is one of `"open"`/`"closed"`/`"all"`; an unrecognized value
/// behaves like `"all"` (see [`render_issues_list`]'s own filter). Each tab
/// carries how many issues it would list under the other filters.
fn status_tabs(repo_name: &str, query: &IssueListQuery, counts: [usize; 3], locale: Locale) -> Html {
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
/// `"all"`) shows every issue. Tracker filters, sorts and cuts the page, so
/// only the shown rows cross loopback; the assignees they show alone are
/// looked up for avatars.
pub async fn render_issues_list(
    ctx: &AppContext,
    target: &ResolvedRepo,
    repo_name: &str,
    query: &IssueListQuery,
    headers: &HeaderMap,
    locale: Locale,
) -> Result<String, AppError> {
    let status = query.status;
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let viewer = tracker_client::viewer(ctx, headers, target).await?;
    let listed = tracker_client::list_milestones(tracker, &target.uid, &viewer).await?;
    let (milestones, unreadable_milestones) = (listed.items, listed.unreadable);
    let (config, _etag) = target.remote.get_repo_config().await?;
    let choices = FieldChoices::new(&config);
    let mut request = query.request(&milestones, choices.list(IssueField::Priority));
    let reader = login::current_user(ctx, headers).await;
    let pending = PendingQuestions::read(tracker, &target.uid, &viewer, reader.as_ref()).await?;
    // Asked for on their own: among everybody's, the reader's may be past the
    // pages that are read.
    let mut asked_partial = false;
    if query.asked_me {
        request.numbers = Some(match &reader {
            Some(reader) => {
                let mine = PendingQuestions::put_to(tracker, &target.uid, &viewer, reader).await?;
                asked_partial = mine.partial;
                mine.issues()
            }
            None => Vec::new(),
        });
    }
    let view = tracker_client::issue_view(tracker, &target.uid, &viewer, &request).await?;
    let counts = [view.open, view.closed, view.open + view.closed];
    let total = match request.status {
        Some(IssueStatus::Open) => view.open,
        Some(IssueStatus::Closed) => view.closed,
        None => view.open + view.closed,
    };
    let last_page = total.div_ceil(PAGE_SIZE).max(1);
    let page = view.page;
    let pinned = &view.pinned;
    let shown = &view.issues;

    let avatars = gitquarry_core::auth::access::avatar_content_types(
        &ctx.backend(),
        &ctx.cipher,
        shown
            .iter()
            .flat_map(|issue| issue.assignees.iter().take(table::SHOWN_ASSIGNEES).cloned()),
    )
    .await?;
    let logged_in = query.me.is_some();
    let can_file = logged_in && !config.archived;
    let can_bulk_manage = !config.archived && can_moderate_comments(ctx, headers, repo_name).await?;
    let no_matches_hint = match status {
        _ if !query.narrowed() => t::no_issues_yet_hint(locale),
        "open" if !query.filtered() => t::no_open_issues_hint(locale),
        "closed" if !query.filtered() => t::no_closed_issues_hint(locale),
        _ => t::no_matches_hint(locale),
    };
    let csrf_html = csrf_field(headers);
    let saved = match &query.me {
        Some(_) => super::saved_filters::of_repo(ctx, headers, &target.uid).await,
        None => Vec::new(),
    };
    let toolbar = Toolbar {
        repo_name,
        query,
        choices: &choices,
        config: &config,
        milestones: &milestones,
        locale,
    };
    let table = IssueTable {
        repo_name,
        query,
        choices: &choices,
        config: &config,
        milestones: &milestones,
        avatars: &avatars,
        issues: shown,
        empty_hint: &no_matches_hint,
        pending: &pending,
        locale,
    };

    let open: Vec<_> = milestones
        .iter()
        .filter(|m| m.status == MilestoneStatus::Open)
        .cloned()
        .collect();
    let dialog = can_file.then_some(TaskDialog {
        repo_name,
        config: &config,
        milestones: &open,
        unreadable_milestones,
        csrf_html: &csrf_html,
    });

    let listing = html! {
        (status_tabs(repo_name, query, counts, locale))
        (unreadable_notice(view.unreadable, t::unreadable_issues_warning, locale))
        (unreadable_notice(unreadable_milestones, milestones_t::unreadable_milestones_warning, locale))
        div class="issue-toolbar" {
            (toolbar.filters())
            (super::saved_filters::panel(repo_name, &query.q, logged_in && query.q_error.is_none(), &saved, &csrf_html, locale))
        }
        @if let Some(error) = &query.q_error {
            p id="issue-query-error" class="flash flash-err" role="alert" { (error) }
        }
        (toolbar.actions())
        @if query.asked_me && query.q_error.is_none() {
            p id="issue-asked-filter" class="muted" { (questions_t::filter_for_me_active(locale)) }
        }
        @if pending.partial || asked_partial {
            p class="muted" id="questions-partial" { (questions_t::partial_notice(locale)) }
        }
        @if query.filtered() && query.q_error.is_none() {
            p id="issue-active-filter" class="muted" {
                (t::active_filter(locale, &query.active_filter())) " "
                a id="quick-clear" href=(format!("/{}?view=issues", url_encode(repo_name))) { (t::quick_clear_filters(locale)) }
            }
        }
        @if !pinned.is_empty() && page == 1 {
            section id="issue-pinned" {
                h4 { (t::pinned_heading(locale)) }
                ul {
                    @for pin in pinned {
                        li id=(format!("issue-pinned-{}", pin.number)) {
                            a href=(repo_link(repo_name, "issue", "").number(pin.number).to_string()) { "#" (pin.number) " " (pin.title) }
                            (super::confidential_badge(pin.confidential, locale))
                        }
                    }
                }
            }
        }
        p class="muted" id="issue-count" { (t::issue_count(locale, total)) }
        @if can_bulk_manage {
            form method="post" action="/_issues/bulk" data-bulk="" {
                (PreEscaped(&csrf_html))
                input type="hidden" name="repo" value=(repo_name);
                (table.render(true))
                @if !shown.is_empty() {
                    (bulk_bar(&choices, &config, &milestones, repo_name, locale))
                }
            }
        } @else {
            (table.render(false))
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
    };
    Ok(html! {
        div class="task-refresh" data-task-refresh="" { (listing) }
        (super::shortcuts::help_panel(repo_name, super::shortcuts::Shortcuts { new: can_file, search: true, ..Default::default() }, locale))
        @if let Some(dialog) = &dialog {
            (dialog.render(false, locale))
        }
    }
    .into_string())
}
