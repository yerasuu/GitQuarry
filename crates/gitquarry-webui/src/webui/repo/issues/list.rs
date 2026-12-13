//! The `issues` view: the filtered, sorted list with its bulk-action form.

use super::fields::{self, FieldChoices, IssueField};
use super::{can_moderate_comments, state_label, status_badge_class, tracker_unavailable};
use crate::auth::web::login;
use crate::webui::{AppError, csrf_field, repo_link, tracker_client, url_encode};
use axum::http::HeaderMap;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::IssueStatus;
use maud::{Markup, PreEscaped, html};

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
    pub sort_by_priority: bool,
}

impl IssueListQuery<'_> {
    /// Every parameter but `status`, as `&key=value` pairs, so a status tab
    /// keeps the rest of the view.
    fn suffix_without_status(&self) -> String {
        let mut suffix = String::new();
        for (key, value) in [("q", self.q), ("priority", self.priority), ("kind", self.kind)] {
            if let Some(value) = value {
                suffix.push_str(&format!("&{key}={}", url_encode(value)));
            }
        }
        if self.sort_by_priority {
            suffix.push_str("&sort=priority");
        }
        suffix
    }
}

/// `status` is one of `"open"`/`"closed"`/`"all"`; an unrecognized value
/// behaves like `"all"` (see [`render_issues_list`]'s own filter).
fn status_tabs(repo_name: &str, query: &IssueListQuery<'_>, locale: Locale) -> Markup {
    let q_suffix = query.suffix_without_status();
    let status = query.status;
    let tabs: Vec<(&str, String, String)> = [
        ("open", t::open_status(locale)),
        ("closed", t::closed_status(locale)),
        ("all", t::all_status_filter(locale)),
    ]
    .into_iter()
    .map(|(id, label)| {
        (
            id,
            format!("/{}?view=issues&status={id}{q_suffix}", url_encode(repo_name)),
            label,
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
/// `"all"`) shows every issue. `query.q`, when given, further keeps only issues
/// whose title or body contains it (case-insensitive) — same
/// substring-`retain()` shape `auth::web::users::handler_users_get`/
/// `groups::handler_groups_get` already use for their own `?q=` filters,
/// applied at this layer rather than tracker's own list query for the same
/// reason: a repo's issue count is small enough that filtering the
/// already-fetched `Vec` in place is simpler than adding a text-search
/// parameter to the loopback call. Priority, kind and the priority sort
/// are applied here for the same reason (`fields::narrow_and_sort`).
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
    let (config, _etag) = target.remote.get_repo_config().await?;
    match status {
        "open" => issues.retain(|issue| issue.status == IssueStatus::Open),
        "closed" => issues.retain(|issue| issue.status == IssueStatus::Closed),
        _ => {}
    }
    if let Some(q) = q {
        let q_lower = q.to_ascii_lowercase();
        issues.retain(|issue| {
            issue.title.to_ascii_lowercase().contains(&q_lower) || issue.body.to_ascii_lowercase().contains(&q_lower)
        });
    }
    let avatars = gitquarry_core::auth::access::avatar_content_types(
        &ctx.backend(),
        &ctx.cipher,
        issues.iter().map(|issue| issue.author.clone()),
    )
    .await;
    let logged_in = login::current_user(ctx, headers).await.is_some();
    let can_bulk_manage = can_moderate_comments(ctx, headers, repo_name).await?;
    let choices = FieldChoices::new(&config);
    fields::narrow_and_sort(&mut issues, query, &choices);
    let narrowed = q.is_some() || status != "open" || query.priority.is_some() || query.kind.is_some();
    let no_matches_hint = if narrowed {
        t::no_matches_hint(locale)
    } else {
        t::no_issues_yet_hint(locale)
    };
    let csrf_html = csrf_field(headers);

    Ok(html! {
        (status_tabs(repo_name, query, locale))
        form method="get" action=(format!("/{}", url_encode(repo_name))) {
            input type="hidden" name="view" value="issues";
            input type="hidden" name="status" value=(status);
            input name="q" value=(q.unwrap_or("")) placeholder=(t::search_issues_placeholder(locale));
            (choices.filter_select(IssueField::Priority, query.priority, locale))
            (choices.filter_select(IssueField::Kind, query.kind, locale))
            select name="sort" aria-label=(t::sort_label(locale)) {
                option value="" { (t::sort_newest_option(locale)) }
                option value="priority" selected[query.sort_by_priority] { (t::sort_priority_option(locale)) }
            }
            button type="submit" { (t::search_button(locale)) }
        }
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
                    @if issues.is_empty() {
                        tr { td colspan="5" { div class="empty-state" { div class="empty-state-title" { (no_matches_hint) } } } }
                    }
                    @for issue in &issues {
                        tr {
                            td { input type="checkbox" name="numbers" value=(issue.number); }
                            td { (issue.number) }
                            td { a href=(repo_link(repo_name, "issue", "").number(issue.number).to_string()) { (issue.title) } (choices.badges(issue, locale)) }
                            td { span class=(status_badge_class(issue.status)) { (state_label(issue, &config, locale)) } }
                            td { (crate::webui::identicon::account_avatar(&issue.author, avatars.get(&issue.author).map(String::as_str))) " " (issue.author) }
                        }
                    }
                }
                }
                @if !issues.is_empty() {
                    p {
                        select name="action" {
                            option value="close" { (t::bulk_close_option(locale)) }
                            option value="reopen" { (t::bulk_reopen_option(locale)) }
                        }
                        button type="submit" { (t::bulk_apply_button(locale)) }
                    }
                }
            }
        } @else {
            div class="table-scroll" {
            table class="list" {
                tr { th { (t::number_column(locale)) } th { (t::title_column(locale)) } th { (t::status_column(locale)) } th { (t::author_column(locale)) } }
                @if issues.is_empty() {
                    tr { td colspan="4" { div class="empty-state" { div class="empty-state-title" { (no_matches_hint) } } } }
                }
                @for issue in &issues {
                    tr {
                        td { (issue.number) }
                        td { a href=(repo_link(repo_name, "issue", "").number(issue.number).to_string()) { (issue.title) } (choices.badges(issue, locale)) }
                        td { span class=(status_badge_class(issue.status)) { (state_label(issue, &config, locale)) } }
                        td { (crate::webui::identicon::account_avatar(&issue.author, avatars.get(&issue.author).map(String::as_str))) " " (issue.author) }
                    }
                }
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
