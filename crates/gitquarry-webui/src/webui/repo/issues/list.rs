//! The `issues` view: the filtered, sorted list with its bulk-action form.

use super::fields::{self, FieldChoices, IssueField};
use super::{can_moderate_comments, state_label, status_badge_class, tracker_unavailable};
use crate::webui::PreEscaped;
use crate::webui::repo::components::{label_pill, unreadable_notice};
use crate::webui::{AppError, csrf_field, repo_link, tracker_client, url_encode};
use axum::http::HeaderMap;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::storage::entities::IssueChoice;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_i18n::web::repo::milestones as milestones_t;
use gitquarry_wire::tracker::{
    AssigneeFilter, IssueQuery, IssueStatus, IssueValueFilter, IssueViewRequest, IssueViewSort, MAX_QUERY_BYTES,
    MAX_QUERY_TERMS, MilestoneFilter as QueryMilestone, MilestoneStatus, MilestoneSummaryDto, QueryError,
    QueryErrorKind, QuerySort, StateFilter,
};
use maud::{Html, html};
use std::collections::HashMap;

/// Issues on one page of the list.
const PAGE_SIZE: usize = 25;

/// The filter value for "has none" on the label, assignee and milestone
/// filters, as on priority and kind.
const NONE: &str = "none";

/// The list's order. Ties keep newest first.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IssueSort {
    Newest,
    Oldest,
    /// Latest `updated_at` first.
    Updated,
    /// The repo's priority order, first highest.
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

/// The issue list's query: the free-form `q` (`gitquarry_wire::tracker::IssueQuery`
/// syntax) with the older `label`, `assignee`, `milestone`, `author` and
/// `status` parameters folded into it, so links made before `q` took the
/// syntax keep working.
#[derive(Clone)]
pub struct IssueListQuery {
    /// `"open"`/`"closed"`/`"all"`.
    pub(super) status: &'static str,
    q: String,
    /// What `q` parsed to, without its `is:` (the tabs own the state).
    parsed: IssueQuery,
    /// `parsed` plus the older parameters; what narrows the list.
    effective: IssueQuery,
    q_error: Option<String>,
    pub(super) priority: Option<String>,
    pub(super) kind: Option<String>,
    label: Option<String>,
    assignee: Option<String>,
    milestone: Option<MilestoneFilter>,
    author: Option<String>,
    pub(super) sort: IssueSort,
    /// The `sort` parameter alone, which links carry; `sort` also takes `q`'s.
    sort_param: IssueSort,
    me: Option<String>,
    /// 1-based. A page past the last shows the last one.
    page: usize,
}

impl IssueListQuery {
    /// Reads the list's URL parameters. `me` is the logged-in username, which
    /// `assignee:me` resolves to. A malformed `q` is not an error here: it is
    /// kept, with a localized message, so the page can show it beside the
    /// input and the list is empty instead of unfiltered.
    pub(crate) fn from_params(
        params: &HashMap<String, String>,
        me: Option<&str>,
        locale: Locale,
    ) -> Result<Self, AppError> {
        let param = |key: &str| params.get(key).map(|v| v.trim()).filter(|v| !v.is_empty());
        let choice = |key: &str| -> Result<Option<String>, AppError> {
            let value = params.get(key).filter(|v| !v.is_empty());
            if let Some(id) = value.filter(|v| *v != NONE) {
                gitquarry_core::validate::validate_issue_choice_id(id).map_err(AppError::bad_request)?;
            }
            Ok(value.cloned())
        };
        let label = param("label");
        if let Some(name) = label {
            crate::validate::validate_label_name(name).map_err(AppError::bad_request)?;
        }
        let assignee = param("assignee");
        if let Some(name) = assignee.filter(|name| *name != NONE && *name != "me") {
            access::validate_username(name).map_err(AppError::bad_request)?;
        }
        let author = param("author");
        if let Some(name) = author {
            access::validate_username(name).map_err(AppError::bad_request)?;
        }
        let milestone = match param("milestone") {
            None => None,
            Some(NONE) => Some(MilestoneFilter::None),
            Some(raw) => Some(MilestoneFilter::Number(raw.parse().map_err(|_| {
                AppError::bad_request(anyhow::anyhow!("invalid milestone filter {raw:?}"))
            })?)),
        };
        let sort_raw = param("sort").unwrap_or("");
        let sort_param = IssueSort::parse(sort_raw)
            .ok_or_else(|| AppError::bad_request(anyhow::anyhow!("unknown issue sort {sort_raw:?}")))?;
        let page = match param("page") {
            None => 1,
            Some(raw) => raw
                .parse()
                .ok()
                .filter(|page| *page >= 1)
                .ok_or_else(|| AppError::bad_request(anyhow::anyhow!("invalid page {raw:?}")))?,
        };

        let q = params.get("q").cloned().unwrap_or_default();
        let (mut parsed, mut q_error) = match q.parse::<IssueQuery>() {
            Ok(parsed) => (parsed, None),
            Err(error) => (IssueQuery::default(), Some(describe_error(&error, locale))),
        };
        let q_state = parsed.state.take();
        let status = match q_state {
            Some(StateFilter::Open) => "open",
            Some(StateFilter::Closed) => "closed",
            None => match params.get("status").map(String::as_str) {
                None | Some("open") => "open",
                Some("closed") => "closed",
                Some(_) => "all",
            },
        };

        let mut effective = parsed.clone();
        match label {
            Some(NONE) => effective.no_label = true,
            Some(name) if !effective.labels.iter().any(|l| l == name) => effective.labels.push(name.to_owned()),
            _ => {}
        }
        if effective.assignee.is_none() {
            effective.assignee = assignee.map(|name| match name {
                NONE => AssigneeFilter::None,
                "me" => AssigneeFilter::Me,
                name => AssigneeFilter::User(name.to_owned()),
            });
        }
        if effective.author.is_none() {
            effective.author = author.map(str::to_owned);
        }
        if effective.milestone.is_none() {
            effective.milestone = milestone.map(|m| match m {
                MilestoneFilter::None => QueryMilestone::None,
                MilestoneFilter::Number(number) => QueryMilestone::Named(number.to_string()),
            });
        }
        let sort = match effective.sort {
            None => sort_param,
            Some(QuerySort::CreatedDesc) => IssueSort::Newest,
            Some(QuerySort::CreatedAsc) => IssueSort::Oldest,
            Some(QuerySort::UpdatedDesc) => IssueSort::Updated,
            Some(QuerySort::CommentsDesc) => {
                q_error.get_or_insert_with(|| t::query_sort_unsupported(locale, "comments-desc"));
                sort_param
            }
        };
        if q_error.is_none() && effective.assignee == Some(AssigneeFilter::Me) && me.is_none() {
            q_error = Some(t::query_me_needs_login(locale));
        }

        Ok(Self {
            status,
            q,
            parsed,
            effective,
            q_error,
            priority: choice("priority")?,
            kind: choice("kind")?,
            label: label.map(str::to_owned),
            assignee: assignee.map(str::to_owned),
            milestone,
            author: author.map(str::to_owned),
            sort,
            sort_param,
            me: me.map(str::to_owned),
            page,
        })
    }

    /// The list's URL with `status` and `page` replaced and every other
    /// parameter kept, so a tab or a page link doesn't drop the filters.
    fn link(&self, repo_name: &str, status: &str, page: usize) -> String {
        let mut url = format!("/{}?view=issues&status={}", url_encode(repo_name), url_encode(status));
        let q = if self.q_error.is_some() {
            self.q.trim().to_owned()
        } else {
            self.parsed.to_string()
        };
        for (key, value) in [
            ("q", Some(q.as_str()).filter(|q| !q.is_empty())),
            ("priority", self.priority.as_deref()),
            ("kind", self.kind.as_deref()),
            ("label", self.label.as_deref()),
            ("assignee", self.assignee.as_deref()),
            ("author", self.author.as_deref()),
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
        if self.sort_param != IssueSort::Newest {
            url.push_str(&format!("&sort={}", self.sort_param.param()));
        }
        if page > 1 {
            url.push_str(&format!("&page={page}"));
        }
        url
    }

    /// Whether anything besides the status tab narrows the list.
    fn filtered(&self) -> bool {
        self.q_error.is_some()
            || self.effective != IssueQuery::default()
            || self.priority.is_some()
            || self.kind.is_some()
    }

    fn narrowed(&self) -> bool {
        self.status != "open" || self.filtered()
    }

    /// This query with the assignee (and the older `assignee` parameter)
    /// replaced, for a link that toggles it.
    fn with_assignee(&self, assignee: Option<AssigneeFilter>) -> Self {
        let mut other = self.clone();
        other.parsed.assignee = assignee;
        other.assignee = None;
        other
    }

    fn with_author(&self, author: Option<String>) -> Self {
        let mut other = self.clone();
        other.parsed.author = author;
        other.author = None;
        other
    }

    /// The effective filter as a query string, state included, for display.
    fn active_filter(&self) -> String {
        let mut shown = self.effective.clone();
        shown.state = match self.status {
            "open" => Some(StateFilter::Open),
            "closed" => Some(StateFilter::Closed),
            _ => None,
        };
        if shown.sort.is_none() && self.sort != IssueSort::Newest {
            shown.sort = match self.sort {
                IssueSort::Oldest => Some(QuerySort::CreatedAsc),
                IssueSort::Updated => Some(QuerySort::UpdatedDesc),
                IssueSort::Newest | IssueSort::Priority => None,
            };
        }
        shown.to_string()
    }

    /// What tracker is asked for. `milestones` turns a milestone named by
    /// title into numbers; `priorities` is the repo's order, highest first.
    fn request(&self, milestones: &[MilestoneSummaryDto], priorities: &[IssueChoice]) -> IssueViewRequest {
        let q = &self.effective;
        let mut matches_nothing = self.q_error.is_some();
        let assignee = match &q.assignee {
            None => None,
            Some(AssigneeFilter::None) => Some(IssueValueFilter::Unset),
            Some(AssigneeFilter::User(name)) => Some(IssueValueFilter::Is(name.clone())),
            Some(AssigneeFilter::Me) => {
                matches_nothing |= self.me.is_none();
                self.me.clone().map(IssueValueFilter::Is)
            }
        };
        let milestone = q.milestone.as_ref().map(|filter| match filter {
            QueryMilestone::None => IssueValueFilter::Unset,
            QueryMilestone::Named(name) => IssueValueFilter::Is(
                name.parse()
                    .ok()
                    .into_iter()
                    .chain(milestones.iter().filter(|m| m.title == *name).map(|m| m.number))
                    .collect(),
            ),
        });
        let choice = |value: &Option<String>| {
            value.as_ref().map(|id| match id.as_str() {
                fields::NONE => IssueValueFilter::Unset,
                _ => IssueValueFilter::Is(id.clone()),
            })
        };
        IssueViewRequest {
            status: match self.status {
                "open" => Some(IssueStatus::Open),
                "closed" => Some(IssueStatus::Closed),
                _ => None,
            },
            matches_nothing,
            labels: q.labels.clone(),
            no_label: q.no_label,
            assignee,
            milestone,
            author: q.author.clone(),
            priority: choice(&self.priority),
            kind: choice(&self.kind),
            text: q.text.clone(),
            sort: match self.sort {
                IssueSort::Newest => IssueViewSort::Newest,
                IssueSort::Oldest => IssueViewSort::Oldest,
                IssueSort::Updated => IssueViewSort::Updated,
                IssueSort::Priority => IssueViewSort::Priority(priorities.iter().map(|c| c.id.clone()).collect()),
            },
            page: self.page,
            page_size: PAGE_SIZE,
            offset: None,
        }
    }
}

fn describe_error(error: &QueryError, locale: Locale) -> String {
    let detail = match &error.kind {
        QueryErrorKind::TooLong => t::query_too_long(locale, MAX_QUERY_BYTES),
        QueryErrorKind::TooManyTerms => t::query_too_many_terms(locale, MAX_QUERY_TERMS),
        QueryErrorKind::UnterminatedQuote => t::query_unterminated_quote(locale),
        QueryErrorKind::BadEscape => t::query_bad_escape(locale),
        QueryErrorKind::UnexpectedQuote => t::query_unexpected_quote(locale),
        QueryErrorKind::ExpectedSpace => t::query_expected_space(locale),
        QueryErrorKind::UnknownKey(key) => t::query_unknown_key(locale, key),
        QueryErrorKind::EmptyValue => t::query_empty_value(locale),
        QueryErrorKind::BadValue { key, value } => t::query_bad_value(locale, key, value),
        QueryErrorKind::DuplicateKey(key) => t::query_duplicate_key(locale, key),
        QueryErrorKind::Conflict(why) => t::query_conflict(locale, why),
        // `QueryErrorKind` may grow; its own wording beats hiding the fault.
        _ => return t::query_invalid(locale, &error.to_string()),
    };
    t::query_invalid(locale, &t::query_at_byte(locale, error.position, &detail))
}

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
/// only the shown rows cross loopback; their authors alone are looked up for
/// avatars.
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
    let listed = tracker_client::list_milestones(tracker, &target.uid).await?;
    let (milestones, unreadable_milestones) = (listed.items, listed.unreadable);
    let (config, _etag) = target.remote.get_repo_config().await?;
    let choices = FieldChoices::new(&config);
    let request = query.request(&milestones, choices.list(IssueField::Priority));
    let view = tracker_client::issue_view(tracker, &target.uid, &request).await?;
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
        shown.iter().map(|issue| issue.author.clone()),
    )
    .await?;
    let logged_in = query.me.is_some();
    let can_bulk_manage = can_moderate_comments(ctx, headers, repo_name).await?;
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
    let label_names: Vec<&str> = config.labels.iter().map(|label| label.name.as_str()).collect();
    let orphan_label = query
        .label
        .as_deref()
        .filter(|name| *name != NONE && !label_names.contains(name));
    let orphan_milestone = match query.milestone {
        Some(MilestoneFilter::Number(number)) if !milestones.iter().any(|m| m.number == number) => Some(number),
        _ => None,
    };
    let quick_filters = query.me.as_deref().map(|me| {
        let assigned = query.effective.assignee == Some(AssigneeFilter::Me);
        let created = query.effective.author.as_deref() == Some(me);
        let assigned_to = query.with_assignee((!assigned).then_some(AssigneeFilter::Me));
        let created_by = query.with_author((!created).then(|| me.to_owned()));
        (
            (assigned, assigned_to.link(repo_name, status, 1)),
            (created, created_by.link(repo_name, status, 1)),
        )
    });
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
                        td { input type="checkbox" name="numbers" value=(issue.number) aria-label=(t::select_issue_label(locale, issue.number)); }
                    }
                    td { (issue.number) }
                    td {
                        a href=(repo_link(repo_name, "issue", "").number(issue.number).to_string()) { (issue.title) }
                        @let (done, total) = crate::webui::markdown::task_counts(&issue.body);
                        @if total > 0 { " " span class="muted" { (t::task_progress(locale, done, total)) } }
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
        (unreadable_notice(view.unreadable, t::unreadable_issues_warning, locale))
        (unreadable_notice(unreadable_milestones, milestones_t::unreadable_milestones_warning, locale))
        form method="get" action=(format!("/{}", url_encode(repo_name))) class="issue-filters" {
            input type="hidden" name="view" value="issues";
            input type="hidden" name="status" value=(status);
            input id="issue-query" data-shortcut="search" name="q" size="32" value=(query.q) aria-label=(t::query_input_label(locale))
                placeholder=(t::query_placeholder(locale)) aria-invalid=[query.q_error.as_ref().map(|_| "true")]
                aria-describedby=[query.q_error.as_ref().map(|_| "issue-query-error")];
            (choices.filter_select(IssueField::Priority, query.priority.as_deref(), locale))
            (choices.filter_select(IssueField::Kind, query.kind.as_deref(), locale))
            select name="label" aria-label=(t::label_filter_label(locale)) {
                option value="" selected[query.label.is_none()] { (t::any_label_option(locale)) }
                option value=(NONE) selected[query.label.as_deref() == Some(NONE)] { (t::no_choice_option(locale)) }
                @for name in &label_names {
                    option value=(name) selected[query.label.as_deref() == Some(*name)] { (name) }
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
            input name="assignee" size="12" value=(query.assignee.as_deref().unwrap_or("")) placeholder=(t::assignee_filter_placeholder(locale)) aria-label=(t::assignee_filter_placeholder(locale));
            input name="author" size="12" value=(query.author.as_deref().unwrap_or("")) placeholder=(t::author_filter_placeholder(locale)) aria-label=(t::author_filter_placeholder(locale));
            select name="sort" aria-label=(t::sort_label(locale)) {
                @for (sort, label) in &sorts {
                    option value=(sort.param()) selected[query.sort == *sort] { (label) }
                }
            }
            button type="submit" { (t::search_button(locale)) }
        }
        @if let Some(error) = &query.q_error {
            p id="issue-query-error" class="flash flash-err" role="alert" { (error) }
        }
        @if let Some(((assigned, assigned_link), (created, created_link))) = &quick_filters {
            p id="issue-quick-filters" class="quick-filters" aria-label=(t::quick_filters_label(locale)) {
                a id="quick-assigned-to-me" class=(if *assigned { "btn active" } else { "btn" })
                    aria-pressed=(assigned) href=(assigned_link) { (t::quick_assigned_to_me(locale)) }
                " "
                a id="quick-created-by-me" class=(if *created { "btn active" } else { "btn" })
                    aria-pressed=(created) href=(created_link) { (t::quick_created_by_me(locale)) }
            }
        }
        @if query.filtered() && query.q_error.is_none() {
            p id="issue-active-filter" class="muted" {
                (t::active_filter(locale, &query.active_filter())) " "
                a id="quick-clear" href=(format!("/{}?view=issues", url_encode(repo_name))) { (t::quick_clear_filters(locale)) }
            }
        }
        (super::saved_filters::panel(repo_name, &query.q, logged_in && query.q_error.is_none(), &saved, &csrf_html, locale))
        @if !pinned.is_empty() && page == 1 {
            section id="issue-pinned" {
                h4 { (t::pinned_heading(locale)) }
                ul {
                    @for pin in pinned {
                        li id=(format!("issue-pinned-{}", pin.number)) {
                            a href=(repo_link(repo_name, "issue", "").number(pin.number).to_string()) { "#" (pin.number) " " (pin.title) }
                        }
                    }
                }
            }
        }
        p class="muted" id="issue-count" { (t::issue_count(locale, total)) }
        @if can_bulk_manage {
            form method="post" action="/_issues/bulk" {
                (PreEscaped(&csrf_html))
                input type="hidden" name="repo" value=(repo_name);
                div class="table-scroll" {
                table class="list issue-rows" {
                    tr {
                        th scope="col" { span class="sr-only" { (t::select_column_label(locale)) } }
                        th scope="col" { (t::number_column(locale)) } th scope="col" { (t::title_column(locale)) } th scope="col" { (t::status_column(locale)) } th scope="col" { (t::author_column(locale)) }
                    }
                    (rows(true))
                }
                }
                @if !shown.is_empty() {
                    // One action per submit; the fields beside it are read
                    // only by the action that needs them.
                    p id="issue-bulk-actions" {
                        select name="action" aria-label=(t::bulk_action_label(locale)) {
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
                        input name="assignee" size="12" placeholder=(t::bulk_assignee_placeholder(locale)) aria-label=(t::bulk_assignee_placeholder(locale));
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
            table class="list issue-rows" {
                tr { th scope="col" { (t::number_column(locale)) } th scope="col" { (t::title_column(locale)) } th scope="col" { (t::status_column(locale)) } th scope="col" { (t::author_column(locale)) } }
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
        (super::shortcuts::help_panel(repo_name, super::shortcuts::Shortcuts { new: logged_in, search: true, edit: false }, locale))
    }
    .into_string())
}
