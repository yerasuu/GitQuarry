//! The `issues`/`issue`/`new_issue` views. The `/_issues*` mutation
//! handlers those views' forms POST to live in [`handlers`]: top-level
//! routes, not nested under the repo's own `/{*repo}` path — same shape as
//! `/_pulls` (`super::pulls`'s doc comment explains why).
//!
//! Unlike a pull request, an issue has no merge/diff/shadow-ref machinery —
//! just a title, a markdown-free body, a status, labels, and assignees.
//!
//! Every read here goes through `ctx.tracker` (`webui::tracker_client`) —
//! `gitquarry-tracker` is its own binary now, never a Rust dependency of
//! this crate (`docs/tracker-binary-split-concept.md`).

use crate::auth::web::login;
use crate::webui::{AppError, csrf_field, repo_link, tracker_client, url_encode};
use axum::http::HeaderMap;
use fields::{FieldChoices, IssueField};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{
    IssueCommentDto, IssueRefDto, IssueRefsDto, IssueRelationsDto, IssueStatus, IssueSummary, MilestoneStatus,
};
use maud::{Markup, PreEscaped, html};

mod fields;

fn tracker_unavailable(locale: Locale) -> AppError {
    AppError::service_unavailable(anyhow::anyhow!(
        "{}",
        gitquarry_i18n::shared::tracker::tracker_not_configured(locale)
    ))
}

fn status_label(status: IssueStatus, locale: Locale) -> String {
    match status {
        IssueStatus::Open => t::open_status(locale),
        IssueStatus::Closed => t::closed_status(locale),
    }
}

/// What the issue's state reads as. A repo still on the default pair shows
/// the localized open/closed it always showed (the pair's stored names are
/// English); a customized one shows the state's own name, or the bare id of
/// a state deleted while the issue was in it.
fn state_label(issue: &IssueSummary, config: &RepoConfig, locale: Locale) -> String {
    if config.workflow_states.is_empty() || issue.state.is_empty() {
        return status_label(issue.status, locale);
    }
    config
        .workflow_states
        .iter()
        .find(|s| s.id == issue.state)
        .map_or_else(|| issue.state.clone(), |s| s.name.clone())
}

/// Same `styler` badge variants the pulls-list status pill already uses —
/// open is `.badge.ok`, closed stays the neutral bare `.badge` (no merged
/// state for an issue).
fn status_badge_class(status: IssueStatus) -> &'static str {
    match status {
        IssueStatus::Open => "badge ok",
        IssueStatus::Closed => "badge",
    }
}

/// State line, state selector and close/reopen button, wrapped in
/// `#issue-actions` — same `data-async`/`data-async-target` fragment shape
/// `webui::repo::pulls::render_pr_actions` already uses, so a change of
/// state refreshes just this block instead of the whole page. The selector
/// only appears once the repo has its own workflow: on the default pair it
/// would just repeat the close/reopen button.
fn render_issue_actions(
    issue: &IssueSummary,
    config: &RepoConfig,
    can_manage: bool,
    repo_name: &str,
    csrf_html: &str,
    locale: Locale,
) -> Markup {
    html! {
        div id="issue-actions" {
            p class="muted" { (state_label(issue, config, locale)) }
            @if can_manage && !config.workflow_states.is_empty() {
                form method="post" action="/_issues/transition" class="inline-form" data-async data-async-target="#issue-actions" {
                    (PreEscaped(csrf_html))
                    input type="hidden" name="repo" value=(repo_name);
                    input type="hidden" name="number" value=(issue.number);
                    select name="state" aria-label=(t::state_label(locale)) {
                        @for state in &config.workflow_states {
                            option value=(state.id) selected[state.id == issue.state] { (state.name) }
                        }
                    }
                    button type="submit" { (t::move_to_state_button(locale)) }
                }
            }
            @if can_manage {
                @match issue.status {
                    IssueStatus::Open => {
                        form method="post" action="/_issues/close" class="inline-form" data-async data-async-target="#issue-actions" {
                            (PreEscaped(csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="number" value=(issue.number);
                            button type="submit" { (t::close_button(locale)) }
                        }
                    }
                    IssueStatus::Closed => {
                        form method="post" action="/_issues/reopen" class="inline-form" data-async data-async-target="#issue-actions" {
                            (PreEscaped(csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="number" value=(issue.number);
                            button type="submit" { (t::reopen_button(locale)) }
                        }
                    }
                }
            }
        }
    }
}

/// `#N title (status)` links, comma-separated.
fn issue_ref_links<'a>(refs: impl IntoIterator<Item = &'a IssueRefDto>, repo_name: &str, locale: Locale) -> Markup {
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
pub(super) fn render_mentioned_in(refs: &IssueRefsDto, repo_name: &str, locale: Locale) -> Markup {
    html! {
        @if !refs.issues.is_empty() || refs.partial {
            p class="muted" id="mentioned-in" {
                (t::mentioned_in_label(locale)) ": " (issue_ref_links(&refs.issues, repo_name, locale))
                @if refs.partial { " " (t::mentions_partial_hint(locale, MENTION_SCAN_CAP)) }
            }
        }
    }
}

fn render_ancestors(issue: &IssueSummary, relations: &IssueRelationsDto, repo_name: &str, locale: Locale) -> Markup {
    html! {
        @if !relations.ancestors.is_empty() {
            nav aria-label=(t::hierarchy_nav_label(locale)) {
                ol class="breadcrumb" {
                    @for ancestor in &relations.ancestors {
                        li class="breadcrumb-item" {
                            a href=(repo_link(repo_name, "issue", "").number(ancestor.number).to_string()) { "#" (ancestor.number) " " (ancestor.title) }
                        }
                        li class="breadcrumb-sep" aria-hidden="true" { "/" }
                    }
                    li class="breadcrumb-item current" aria-current="page" { "#" (issue.number) }
                }
            }
        }
    }
}

/// The banner naming the blockers still open, the estimate, and the
/// dependency and child lists. The banner follows each blocker's state at
/// render time, so closing a blocker clears it with no write to the
/// blocked issue.
fn render_relations(issue: &IssueSummary, relations: &IssueRelationsDto, repo_name: &str, locale: Locale) -> Markup {
    let open_blockers: Vec<&IssueRefDto> = relations
        .blocked_by
        .iter()
        .filter(|blocker| blocker.status == IssueStatus::Open)
        .collect();
    html! {
        @if !open_blockers.is_empty() {
            div class="alert alert-warn" id="issue-blocked" {
                span class="alert-body" { (t::blocked_banner(locale)) " " (issue_ref_links(open_blockers, repo_name, locale)) }
            }
        }
        @if let Some(points) = issue.estimate {
            p class="muted" { (t::estimate_label(locale)) ": " (t::estimate_points(locale, points)) }
        }
        @if !relations.blocked_by.is_empty() {
            p class="muted" { (t::blocked_by_label(locale)) ": " (issue_ref_links(&relations.blocked_by, repo_name, locale)) }
        }
        @if !relations.blocks.is_empty() {
            p class="muted" { (t::blocks_label(locale)) ": " (issue_ref_links(&relations.blocks, repo_name, locale)) }
        }
        @if !relations.children.issues.is_empty() {
            p class="muted" {
                (t::children_label(locale)) ": " (issue_ref_links(&relations.children.issues, repo_name, locale))
                @if relations.children.partial { " " (t::list_partial_hint(locale)) }
            }
        }
        (render_mentioned_in(&relations.mentioned_in, repo_name, locale))
    }
}

fn number_list(refs: &[IssueRefDto]) -> String {
    let mut list = String::new();
    for issue in refs {
        if !list.is_empty() {
            list.push_str(", ");
        }
        list.push_str(&issue.number.to_string());
    }
    list
}

/// Prefilled from [`IssueRelationsDto`], not the issue's own stored lists,
/// so it shows both sides of a one-sided pair and saving it unchanged
/// finishes that pair (`gitquarry_tracker::domain::issue::edit_relations`).
fn render_relations_form(
    issue: &IssueSummary,
    relations: &IssueRelationsDto,
    repo_name: &str,
    csrf_html: &str,
    locale: Locale,
) -> Markup {
    html! {
        h4 { (t::relations_heading(locale)) }
        form method="post" action="/_issues/relations" {
            (PreEscaped(csrf_html))
            input type="hidden" name="repo" value=(repo_name);
            input type="hidden" name="number" value=(issue.number);
            div class="field" {
                label for="issue-parent" { (t::parent_label(locale)) }
                input id="issue-parent" name="parent" size="10" value=(issue.parent.map(|n| n.to_string()).unwrap_or_default()) placeholder=(t::parent_placeholder(locale));
            }
            div class="field" {
                label for="issue-blocked-by" { (t::blocked_by_label(locale)) }
                input id="issue-blocked-by" name="blocked_by" size="40" value=(number_list(&relations.blocked_by)) placeholder=(t::issue_numbers_placeholder(locale));
            }
            div class="field" {
                label for="issue-blocks" { (t::blocks_label(locale)) }
                input id="issue-blocks" name="blocks" size="40" value=(number_list(&relations.blocks)) placeholder=(t::issue_numbers_placeholder(locale));
            }
            div class="field" {
                label for="issue-estimate" { (t::estimate_label(locale)) }
                input id="issue-estimate" name="estimate" type="number" min="0" max="1000" value=(issue.estimate.map(|n| n.to_string()).unwrap_or_default()) placeholder=(t::estimate_placeholder(locale));
            }
            p { button type="submit" { (t::save_button(locale)) } }
        }
    }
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

/// A GET form (linkable/bookmarkable, unlike the settings tab's POST
/// forms) — same shape as `pulls::render_new_pull_form`, minus the
/// branch-picking fields an issue has no use for.
/// `template` is `ISSUE_TEMPLATE.md`'s content from the repo's default
/// branch, if the file exists — pre-fills the body textarea the same way
/// GitHub's own issue template does, editable/clearable before submit like
/// any other pre-filled form field, never enforced at the handler.
/// `draft` is the submitted values to redisplay after a rejected
/// `POST /_issues` (empty title, unknown priority, ...) — all empty for the
/// plain GET landing, same shape `template` already prefilled `body` with
/// before the form could fail. `error`, if `Some`, is that rejection's
/// message.
pub fn render_new_issue_form(
    repo_name: &str,
    template: Option<&str>,
    draft: &NewIssueDraft<'_>,
    config: &RepoConfig,
    error: Option<&str>,
    headers: &HeaderMap,
    locale: Locale,
) -> Markup {
    let NewIssueDraft {
        title,
        body,
        priority,
        kind,
    } = *draft;
    let choices = FieldChoices::new(config);
    html! {
        h3 { (t::new_issue_heading(locale)) }
        @if let Some(msg) = error {
            p class="alert alert-err" { (msg) }
        }
        form method="post" action="/_issues" {
            (PreEscaped(csrf_field(headers)))
            input type="hidden" name="repo" value=(repo_name);
            div class="field" {
                label { (t::title_label(locale)) }
                input name="title" size="40" value=(title);
            }
            div class="field" {
                label { (t::body_label(locale)) }
                textarea name="body" rows="4" cols="60" { (if body.is_empty() { template.unwrap_or("") } else { body }) }
            }
            (choices.select(IssueField::Priority, priority, locale))
            (choices.select(IssueField::Kind, kind, locale))
            p { button type="submit" { (t::create_issue_button(locale)) } }
        }
    }
}

/// What the new-issue form shows filled in.
#[derive(Default, Clone, Copy)]
pub struct NewIssueDraft<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub priority: Option<&'a str>,
    pub kind: Option<&'a str>,
}

/// `true` if the current session can edit/close/reopen this issue: its own
/// author, or `Developer`+ on the repo — same bar and same "the mutation
/// handlers re-check this themselves" reasoning as
/// `pulls::can_manage`.
async fn can_manage(ctx: &AppContext, headers: &HeaderMap, repo_name: &str, author: &str) -> Result<bool, AppError> {
    let Some(user) = login::current_user(ctx, headers).await else {
        return Ok(false);
    };
    if user.username == author {
        return Ok(true);
    }
    let perm = gitquarry_core::auth::access::effective_permission_for_user(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &user,
        repo_name,
    )
    .await?;
    Ok(perm >= Some(Permission::Developer))
}

/// `true` if the current session is `Developer`+ on the repo — no author
/// exemption (unlike [`can_manage`]), since this only ever grants the
/// *delete* override on someone else's comment (`is_moderator`), never edit.
async fn can_moderate_comments(ctx: &AppContext, headers: &HeaderMap, repo_name: &str) -> Result<bool, AppError> {
    let Some(user) = login::current_user(ctx, headers).await else {
        return Ok(false);
    };
    let perm = gitquarry_core::auth::access::effective_permission_for_user(
        ctx.backend().as_ref(),
        &ctx.cipher,
        &user,
        repo_name,
    )
    .await?;
    Ok(perm >= Some(Permission::Developer))
}

/// An issue's own body, or one of its thread comments, as HTML: resolve the
/// `#123` mentions, then render — same two-step treatment `merges::render_body`
/// gives an MR's own body/comments/reviews, for the same untrusted-markdown
/// reason.
async fn render_body(ctx: &AppContext, target: &ResolvedRepo, repo_name: &str, body: &str) -> String {
    let mentions = super::components::resolve_number_mentions(ctx, target, repo_name, body).await;
    crate::webui::markdown::render_with_mentions(body, &mentions)
}

pub async fn render_issue_detail(
    ctx: &AppContext,
    target: &ResolvedRepo,
    repo_name: &str,
    number: u64,
    headers: &HeaderMap,
    locale: Locale,
) -> Result<String, AppError> {
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let Some(issue) = tracker_client::get_issue(tracker, &target.uid, number).await? else {
        return Err(AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::tracker::issue_not_found(locale, number)
        )));
    };
    let relations = tracker_client::issue_relations(tracker, &target.uid, number)
        .await?
        .unwrap_or_default();
    let can_manage = can_manage(ctx, headers, repo_name, &issue.author).await?;
    let can_moderate_comments = can_moderate_comments(ctx, headers, repo_name).await?;
    let comments: Vec<IssueCommentDto> = tracker_client::list_issue_comments(tracker, &target.uid, number).await?;
    let viewer = login::current_user(ctx, headers).await.map(|u| u.username);
    let logged_in = viewer.is_some();
    let (config, _etag) = target.remote.get_repo_config().await?;
    let label_colors: std::collections::HashMap<&str, &str> = config
        .labels
        .iter()
        .map(|l| (l.name.as_str(), l.color.as_str()))
        .collect();
    let milestones = tracker_client::list_milestones(tracker, &target.uid).await?;
    let milestone_title = issue
        .milestone
        .and_then(|number| milestones.iter().find(|m| m.number == number))
        .map(|m| format!("#{} {}", m.number, m.title));
    // The one the issue already holds stays selectable even when closed;
    // otherwise saving this form would silently clear it.
    let selectable_milestones: Vec<_> = milestones
        .into_iter()
        .filter(|m| m.status == MilestoneStatus::Open || issue.milestone == Some(m.number))
        .collect();
    let csrf_html = csrf_field(headers);
    let choices = FieldChoices::new(&config);
    let body_html = render_body(ctx, target, repo_name, &issue.body).await;
    let mut comment_htmls = Vec::with_capacity(comments.len());
    for comment in &comments {
        comment_htmls.push(render_body(ctx, target, repo_name, &comment.body).await);
    }

    Ok(html! {
        (render_ancestors(&issue, &relations, repo_name, locale))
        h3 { "#" (issue.number) " " (issue.title) }
        (render_relations(&issue, &relations, repo_name, locale))
        p class="muted" { (t::opened_by_prefix(locale)) (issue.author) (t::opened_by_middle(locale)) (issue.created_at) }
        @if issue.priority.is_some() || issue.kind.is_some() {
            p id="issue-fields" { (choices.badges(&issue, locale)) }
        }
        @if !issue.labels.is_empty() {
            p {
                @for name in &issue.labels {
                    (super::components::label_pill(name, label_colors.get(name.as_str()).copied().unwrap_or("#999999")))
                    " "
                }
            }
        }
        @if !issue.assignees.is_empty() {
            p class="muted" { (t::assignees_label(locale)) ": " (issue.assignees.join(", ")) }
        }
        @if let Some(title) = &milestone_title {
            p class="muted" { (t::milestone_label(locale)) ": " (title) }
        }
        @if !issue.body.is_empty() {
            p { (PreEscaped(&body_html)) }
        }
        (render_issue_actions(&issue, &config, can_manage, repo_name, &csrf_html, locale))

        @if can_manage {
            h4 { (t::edit_heading(locale)) }
            form method="post" action="/_issues/edit" {
                (PreEscaped(&csrf_html))
                input type="hidden" name="repo" value=(repo_name);
                input type="hidden" name="number" value=(issue.number);
                div class="field" {
                    label { (t::title_label(locale)) }
                    input name="title" size="40" value=(issue.title);
                }
                div class="field" {
                    label { (t::body_label(locale)) }
                    textarea name="body" rows="4" cols="60" { (issue.body) }
                }
                div class="field" {
                    label { (t::labels_label(locale)) }
                    input name="labels" size="40" value=(issue.labels.join(", ")) placeholder=(t::labels_placeholder(locale));
                }
                div class="field" {
                    label { (t::assignees_label(locale)) }
                    input name="assignees" size="40" value=(issue.assignees.join(", ")) placeholder=(t::assignees_placeholder(locale));
                }
                div class="field" {
                    label { (t::milestone_label(locale)) }
                    (super::milestones::render_milestone_select(&selectable_milestones, issue.milestone, locale))
                }
                (choices.select(IssueField::Priority, issue.priority.as_deref(), locale))
                (choices.select(IssueField::Kind, issue.kind.as_deref(), locale))
                p { button type="submit" { (t::save_button(locale)) } }
            }
            (render_relations_form(&issue, &relations, repo_name, &csrf_html, locale))
        }

        h4 { (t::comments_heading(locale)) }
        @if comments.is_empty() {
            p class="muted" { (t::no_comments_hint(locale)) }
        }
        @for (i, comment) in comments.iter().enumerate() {
            div class="commit-meta" {
                p class="muted" { strong { (comment.author) } " — " (comment.created_at) }
                p { (PreEscaped(&comment_htmls[i])) }
                @let is_comment_author = viewer.as_deref() == Some(comment.author.as_str());
                @if is_comment_author {
                    details {
                        summary { (t::edit_comment_button(locale)) }
                        form method="post" action="/_issues/comment/edit" {
                            (PreEscaped(&csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="number" value=(issue.number);
                            input type="hidden" name="comment_id" value=(comment.id);
                            textarea name="body" rows="4" cols="60" { (comment.body) }
                            p { button type="submit" { (t::save_button(locale)) } }
                        }
                    }
                }
                @if is_comment_author || can_moderate_comments {
                    form method="post" action="/_issues/comment/delete" class="inline-form" data-confirm=(t::delete_comment_confirm(locale)) {
                        (PreEscaped(&csrf_html))
                        input type="hidden" name="repo" value=(repo_name);
                        input type="hidden" name="number" value=(issue.number);
                        input type="hidden" name="comment_id" value=(comment.id);
                        button type="submit" { (t::delete_comment_button(locale)) }
                    }
                }
            }
        }
        @if logged_in {
            form method="post" action="/_issues/comment" {
                (PreEscaped(&csrf_html))
                input type="hidden" name="repo" value=(repo_name);
                input type="hidden" name="number" value=(issue.number);
                textarea name="body" rows="4" cols="60" {}
                p { button type="submit" { (t::comment_button(locale)) } }
            }
        }
    }
    .into_string())
}

mod handlers;

pub(crate) use handlers::{
    handler_bulk_post, handler_close_post, handler_comment_delete_post, handler_comment_edit_post,
    handler_comment_post, handler_create_post, handler_edit_post, handler_relations_post, handler_reopen_post,
    handler_transition_post,
};
