use super::fields::{FieldChoices, IssueField};
use super::subtasks::Subtasks;
use super::{
    can_manage, can_moderate_comments, linked_merges, sidebar, state_label, status_label, timeline, tracker_unavailable,
};
use crate::auth::web::login;
use crate::webui::PreEscaped;
use crate::webui::flash::kept;
use crate::webui::markdown::{self, TaskBoxes, ThreadMarkdown};
use crate::webui::repo::components::{resolve_number_mentions, unreadable_notice};
use crate::webui::repo::composer;
use crate::webui::{AppError, csrf_field, repo_link, tracker_client};
use axum::http::HeaderMap;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{
    IssueRefDto, IssueRefsDto, IssueRelationsDto, IssueStatus, IssueSummary, MilestoneStatus,
};
use gitquarry_wire::without_contents;
use maud::{Html, html};

/// State line, state selector and close/reopen button, wrapped in
/// `#issue-actions` — same `data-async`/`data-async-target` fragment shape
/// `webui::repo::pulls::render_pr_actions` already uses, so a change of
/// state refreshes just this block instead of the whole page. The selector
/// only appears once the repo has its own workflow: on the default pair it
/// would just repeat the close/reopen button.
///
/// `open_children` is [`super::open_children`]'s: closing over them is
/// allowed, after a notice and a confirmation.
pub(super) fn render_issue_actions(
    issue: &IssueSummary,
    config: &RepoConfig,
    can_manage: bool,
    open_children: Option<&str>,
    repo_name: &str,
    csrf_html: &str,
    locale: Locale,
) -> Html {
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
                        @if let Some(count) = open_children {
                            p class="alert alert-warn" id="issue-open-subtasks" { (t::open_subtasks_notice(locale, count)) }
                        }
                        form method="post" action="/_issues/close" class="inline-form" data-async data-async-target="#issue-actions"
                            data-confirm=[open_children.map(|count| t::close_open_subtasks_confirm(locale, count))] {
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

/// Lock and pin toggles, each a form naming the state it asks for, for
/// `Developer`+ on the repo: tracker refuses anyone else.
fn render_moderation(issue: &IssueSummary, repo_name: &str, csrf_html: &str, locale: Locale) -> Html {
    let toggle = |id: &str, action: &str, enabled: bool, label: String| {
        html! {
            form method="post" action=(action) class="inline-form" id=(id) {
                (PreEscaped(csrf_html))
                input type="hidden" name="repo" value=(repo_name);
                input type="hidden" name="number" value=(issue.number);
                input type="hidden" name="enabled" value=(if enabled { "1" } else { "0" });
                @if let Some(version) = &issue.version {
                    input type="hidden" name="version" value=(version);
                }
                button type="submit" { (label) }
            }
        }
    };
    let (lock_label, pin_label) = (
        if issue.locked {
            t::unlock_button(locale)
        } else {
            t::lock_button(locale)
        },
        if issue.pinned {
            t::unpin_button(locale)
        } else {
            t::pin_button(locale)
        },
    );
    html! {
        div id="issue-moderation" {
            (toggle("issue-lock-form", "/_issues/lock", !issue.locked, lock_label))
            " "
            (toggle("issue-pin-form", "/_issues/pin", !issue.pinned, pin_label))
        }
    }
}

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

fn render_ancestors(issue: &IssueSummary, relations: &IssueRelationsDto, repo_name: &str, locale: Locale) -> Html {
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

/// The banner naming the blockers still open, the estimate, and the
/// dependency lists. The banner follows each blocker's state at
/// render time, so closing a blocker clears it with no write to the
/// blocked issue.
fn render_relations(issue: &IssueSummary, relations: &IssueRelationsDto, repo_name: &str, locale: Locale) -> Html {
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
        @if let Some(points) = issue.estimate {
            p class="muted" { (t::estimate_label(locale)) ": " (t::estimate_points(locale, points)) }
        }
        @if !relations.blocked_by.is_empty() {
            p class="muted" { (t::blocked_by_label(locale)) ": " (issue_ref_links(&relations.blocked_by, repo_name, locale)) }
        }
        @if !relations.blocks.is_empty() {
            p class="muted" { (t::blocks_label(locale)) ": " (issue_ref_links(&relations.blocks, repo_name, locale)) }
        }
        @if !relations.related.is_empty() {
            p class="muted" id="issue-related-to" { (t::related_label(locale)) ": " (issue_ref_links(&relations.related, repo_name, locale)) }
        }
        (render_mentioned_in(&relations.mentioned_in, repo_name, locale))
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
fn render_relations_form(
    issue: &IssueSummary,
    relations: &IssueRelationsDto,
    repo_name: &str,
    csrf_html: &str,
    locale: Locale,
) -> Html {
    html! {
        h3 class="subhead" id="issue-relations" { (t::relations_heading(locale)) }
        form method="post" action="/_issues/relations" {
            (PreEscaped(csrf_html))
            input type="hidden" name="repo" value=(repo_name);
            input type="hidden" name="number" value=(issue.number);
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
            div class="field" {
                label for="issue-estimate" { (t::estimate_label(locale)) }
                input id="issue-estimate" name="estimate" type="number" min="0" max="1000" value=(kept("estimate").unwrap_or_else(|| issue.estimate.map(|n| n.to_string()).unwrap_or_default())) placeholder=(t::estimate_placeholder(locale));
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
        h3 class="subhead" { (t::related_heading(locale)) }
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
    let listed = tracker_client::list_issue_comments(tracker, &target.uid, number).await?;
    let (comments, unreadable_comments) = (listed.items, listed.unreadable);
    // History is secondary to the page: a tracker that cannot answer it
    // must not take the comments down with it.
    let events = match tracker_client::list_issue_events(tracker, &target.uid, number).await {
        Ok(events) => Some(events),
        Err(err) => {
            tracing::warn!(target: "gitquarry_webui::webui::repo::issues", repo = %repo_name, issue = number,
                error = %without_contents(&err), "could not load the issue events");
            None
        }
    };
    let (event_list, partial, unreadable_events) = events
        .as_ref()
        .map_or((&[][..], false, 0), |e| (e.events.as_slice(), e.partial, e.unreadable));
    let viewer = login::current_user(ctx, headers).await.map(|u| u.username);
    let logged_in = viewer.is_some();
    let (config, _etag) = target.remote.get_repo_config().await?;
    let listed = tracker_client::list_milestones(tracker, &target.uid).await?;
    let (milestones, unreadable_milestones) = (listed.items, listed.unreadable);
    let milestone_title = issue.milestone.and_then(|number| {
        super::super::milestones::milestone_name(&milestones, unreadable_milestones, number).map(|name| (number, name))
    });
    // The one the issue already holds stays selectable even when closed;
    // otherwise saving this form would silently clear it.
    let selectable_milestones: Vec<_> = milestones
        .into_iter()
        .filter(|m| m.status == MilestoneStatus::Open || issue.milestone == Some(m.number))
        .collect();
    let csrf_html = csrf_field(headers);
    // Tracker refuses the rest; this only keeps the page from offering it.
    let can_comment = !issue.locked || can_moderate_comments;
    let choices = FieldChoices::new(&config);
    let tasks = TaskBoxes {
        repo: repo_name,
        number: issue.number,
        version: issue.version.as_deref(),
        csrf_html: &csrf_html,
        editable: can_manage,
        check_label: &t::task_check_label(locale),
        uncheck_label: &t::task_uncheck_label(locale),
    };
    // One lookup for the whole thread, so what the page costs doesn't grow with it.
    let bodies: Vec<&str> = std::iter::once(issue.body.as_str())
        .chain(comments.iter().map(|c| c.body.as_str()))
        .collect();
    let mentions = resolve_number_mentions(ctx, target, repo_name, &bodies).await;
    let mut thread = ThreadMarkdown::new(&mentions);
    let body_html = thread.render_with_tasks(&issue.body, &tasks);
    let (tasks_done, tasks_total) = markdown::task_counts(&issue.body);
    let comment_htmls: Vec<String> = comments.iter().map(|c| thread.render(&c.body)).collect();

    let merges = linked_merges::render(ctx, tracker, target, &issue, repo_name, locale).await;

    Ok(html! {
        div class="issue-layout" {
        div class="issue-main" {
        (render_ancestors(&issue, &relations, repo_name, locale))
        h2 class="tracker-title" {
            "#" (issue.number) " " (issue.title)
            @if issue.locked { " " span class="badge warn" id="issue-locked-badge" { (t::locked_badge(locale)) } }
            @if issue.pinned { " " span class="badge accent" id="issue-pinned-badge" { (t::pinned_badge(locale)) } }
        }
        (render_level_mismatch(&issue, &relations, &choices, repo_name, locale))
        (render_relations(&issue, &relations, repo_name, locale))
        p class="muted" { (t::opened_by_prefix(locale)) (issue.author) (t::opened_by_middle(locale)) (issue.created_at) }
        @if issue.status == IssueStatus::Closed {
            @match (&issue.closed_by, &issue.closed_at) {
                (Some(by), Some(at)) => {
                    p class="muted" { (t::closed_by_prefix(locale)) (by) (t::opened_by_middle(locale)) (at) }
                }
                (Some(by), None) => {
                    p class="muted" { (t::closed_by_prefix(locale)) (by) }
                }
                _ => {}
            }
        }
        @if !issue.body.is_empty() {
            div class="readme plain" { (PreEscaped(&body_html)) }
        }
        @if tasks_total > 0 {
            p class="muted" id="issue-task-progress" { (t::task_progress(locale, tasks_done, tasks_total)) }
        }
        (render_issue_actions(&issue, &config, can_manage, super::open_children(&relations).as_deref(), repo_name, &csrf_html, locale))
        @if can_moderate_comments {
            (render_moderation(&issue, repo_name, &csrf_html, locale))
        }
        (Subtasks {
            issue: &issue,
            relations: &relations,
            choices: &choices,
            can_manage,
            repo_name,
            csrf_html: &csrf_html,
            locale,
        }
        .render())
        (merges)

        @if can_manage {
            h3 class="subhead" { (t::edit_heading(locale)) }
            form method="post" action="/_issues/edit" {
                (PreEscaped(&csrf_html))
                input type="hidden" name="repo" value=(repo_name);
                input type="hidden" name="number" value=(issue.number);
                @if let Some(version) = &issue.version {
                    input type="hidden" name="version" value=(version);
                }
                div class="field" {
                    label for="issue-edit-title" { (t::title_label(locale)) }
                    input id="issue-edit-title" name="title" size="40" value=(issue.title) data-shortcut="edit";
                }
                div class="field" {
                    label for="issue-edit-body" { (t::body_label(locale)) }
                    (composer::composer_textarea("issue-edit-body", "body", repo_name, &issue.body))
                }
                div class="field" {
                    label for="issue-edit-labels" { (t::labels_label(locale)) }
                    input id="issue-edit-labels" name="labels" size="40" value=(issue.labels.join(", ")) placeholder=(t::labels_placeholder(locale));
                }
                div class="field" {
                    label for="issue-edit-assignees" { (t::assignees_label(locale)) }
                    input id="issue-edit-assignees" name="assignees" size="40" value=(issue.assignees.join(", ")) placeholder=(t::assignees_placeholder(locale));
                }
                div class="field" {
                    label for="issue-edit-milestone" { (t::milestone_label(locale)) }
                    (super::super::milestones::render_milestone_select(Some("issue-edit-milestone"), &selectable_milestones, unreadable_milestones, issue.milestone, locale))
                    (unreadable_notice(
                        unreadable_milestones,
                        gitquarry_i18n::web::repo::milestones::unreadable_milestones_warning,
                        locale,
                    ))
                }
                (choices.select(IssueField::Priority, "issue", issue.priority.as_deref(), locale))
                (choices.select(IssueField::Kind, "issue", issue.kind.as_deref(), locale))
                p { button type="submit" { (t::save_button(locale)) } }
            }
            (render_relations_form(&issue, &relations, repo_name, &csrf_html, locale))
            (render_related_form(&issue, &relations, repo_name, &csrf_html, locale))
        }

        h3 class="subhead" { (t::comments_heading(locale)) }
        (unreadable_notice(
            unreadable_comments + unreadable_events,
            t::unreadable_thread_warning,
            locale,
        ))
        @if comments.is_empty() && unreadable_comments == 0 {
            p class="muted" { (t::no_comments_hint(locale)) }
        }
        @if events.is_none() {
            p class="muted" id="issue-events-unavailable" { (t::events_unavailable_hint(locale)) }
        }
        @if partial {
            p class="muted" id="issue-events-partial" { (t::events_partial_hint(locale)) }
        }
        @for entry in timeline::merge(&comments, event_list) {
          @match entry {
            timeline::Entry::Event(event) => (timeline::render_event(event, repo_name, locale)),
            timeline::Entry::Comment(i, comment) => {
            div class="commit-meta" {
                p class="muted" { strong { (comment.author) } " — " (comment.created_at) }
                div class="readme plain" { (PreEscaped(&comment_htmls[i])) }
                @let is_comment_author = viewer.as_deref() == Some(comment.author.as_str());
                @if is_comment_author && can_comment {
                    details {
                        summary { (t::edit_comment_button(locale)) }
                        form method="post" action="/_issues/comment/edit" {
                            (PreEscaped(&csrf_html))
                            input type="hidden" name="repo" value=(repo_name);
                            input type="hidden" name="number" value=(issue.number);
                            input type="hidden" name="comment_id" value=(comment.id);
                            @if let Some(version) = &comment.version {
                                input type="hidden" name="version" value=(version);
                            }
                            label class="sr-only" for=(format!("comment-edit-body-{}", comment.id)) { (t::comment_body_label(locale)) }
                            (composer::composer_textarea(&format!("comment-edit-body-{}", comment.id), "body", repo_name, &comment.body))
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
          }
        }
        @if !can_comment {
            p class="alert alert-warn" id="issue-locked-notice" { (t::locked_comment_notice(locale)) }
        } @else if logged_in {
            form method="post" action="/_issues/comment" {
                (PreEscaped(&csrf_html))
                input type="hidden" name="repo" value=(repo_name);
                input type="hidden" name="number" value=(issue.number);
                label class="sr-only" for="comment-body" { (t::comment_body_label(locale)) }
                (composer::composer_textarea("comment-body", "body", repo_name, ""))
                p { button type="submit" { (t::comment_button(locale)) } }
            }
        }
        (super::shortcuts::help_panel(repo_name, super::shortcuts::Shortcuts { new: logged_in, search: false, edit: can_manage }, locale))
        (composer::composer_script(locale))
        }
        (sidebar::Sidebar {
            issue: &issue,
            relations: &relations,
            config: &config,
            choices: &choices,
            milestones: &selectable_milestones,
            unreadable_milestones,
            milestone: milestone_title.as_ref(),
            can_manage,
            repo_name,
            csrf_html: &csrf_html,
            locale,
        }
        .render())
        }
    }
    .into_string())
}
