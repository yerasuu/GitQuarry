//! The issue page: a head, a main column and the side column of fields
//! (`super::sidebar`). `&edit=1` turns the title and description into a form;
//! `&activity=comments` leaves the history out of the thread. `&confidential=1`
//! and `&confidential=0` ask before marking the issue and before taking the
//! mark off.

use super::fields::FieldChoices;
use super::subtasks::Subtasks;
use super::{can_manage, can_moderate_comments, linked_merges, sidebar, tracker_unavailable};
use crate::auth::web::login;
use crate::webui::PreEscaped;
use crate::webui::markdown::{self, TaskBoxes, ThreadMarkdown};
use crate::webui::repo::components::resolve_number_mentions;
use crate::webui::repo::composer;
use crate::webui::{AppError, csrf_field, tracker_client};
use axum::http::HeaderMap;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{MilestoneStatus, QuestionsQuery, TimeQuery};
use gitquarry_wire::without_contents;
use maud::html;
use std::collections::HashMap;

mod actions;
mod activity;
pub(super) mod confidential;
mod edit;
mod head;
mod questions;
mod relations;
mod subscription;
mod time;

use actions::render_issue_actions;
pub(in crate::webui::repo) use relations::render_mentioned_in;

/// The id the title field, outside the edit form, names it by.
const EDIT_FORM: &str = "issue-edit-form";

/// What the page's query string asks for.
#[derive(Clone, Copy)]
pub struct IssueView {
    edit: bool,
    comments_only: bool,
    /// What the reader is about to make of the issue.
    confidential: Option<bool>,
}

impl IssueView {
    pub fn from_params(params: &HashMap<String, String>) -> Self {
        Self {
            edit: params.get("edit").is_some_and(|v| v == "1"),
            comments_only: params.get("activity").is_some_and(|v| v == "comments"),
            confidential: params.get("confidential").and_then(|v| match v.as_str() {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            }),
        }
    }
}

pub async fn render_issue_detail(
    ctx: &AppContext,
    target: &ResolvedRepo,
    repo_name: &str,
    number: u64,
    view: IssueView,
    headers: &HeaderMap,
    locale: Locale,
) -> Result<String, AppError> {
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let seen_by = tracker_client::viewer(ctx, headers, target).await?;
    let missing = || {
        AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::tracker::issue_not_found(locale, number)
        ))
    };
    let Some(issue) = tracker_client::get_issue(tracker, &target.uid, &seen_by, number).await? else {
        return Err(missing());
    };
    // The link of a page left open while somebody else changed it shows the issue.
    if let Some(wanted) = view.confidential
        && wanted != issue.confidential
        && seen_by.sees_confidential()
    {
        return Ok(confidential::render(&issue, wanted, repo_name, &csrf_field(headers), locale).into_string());
    }
    let relations = tracker_client::issue_relations(tracker, &target.uid, &seen_by, number)
        .await?
        .unwrap_or_default();
    let (config, _etag) = target.remote.get_repo_config().await?;
    let can_manage = !config.archived && can_manage(ctx, headers, repo_name, &issue).await?;
    let can_moderate_comments = !config.archived && can_moderate_comments(ctx, headers, repo_name).await?;
    // It can become hidden between the two reads.
    let listed = tracker_client::list_issue_comments(tracker, &target.uid, &seen_by, number)
        .await?
        .ok_or_else(missing)?;
    let (comments, unreadable_comments) = (listed.items, listed.unreadable);
    let query = QuestionsQuery {
        is_moderator: can_moderate_comments,
        ..QuestionsQuery::default()
    };
    let asked = tracker_client::issue_questions(tracker, &target.uid, &seen_by, number, &query)
        .await
        .map_err(tracker_client::app_error)?
        .ok_or_else(missing)?;
    // Not `can_moderate_comments`, which an archived repo turns off for everybody.
    let reader = TimeQuery {
        uid: seen_by.uid().cloned(),
        is_moderator: seen_by.sees_confidential(),
    };
    // History is secondary to the page: a tracker that cannot answer it
    // must not take the comments down with it.
    let events = match tracker_client::list_issue_events(tracker, &target.uid, &seen_by, number, &reader).await {
        Ok(events) => events,
        Err(err) => {
            tracing::warn!(target: "gitquarry_webui::webui::repo::issues", repo = %repo_name, issue = number,
                error = %without_contents(&err), "could not load the issue events");
            None
        }
    };
    let (partial, unreadable_events) = events.as_ref().map_or((false, 0), |e| (e.partial, e.unreadable));
    // Secondary to the page too: an entry that can't be read costs this block alone.
    let time = match tracker_client::issue_time(tracker, &target.uid, &seen_by, number, &reader).await {
        Ok(Some(time)) => Some(time),
        Ok(None) => return Err(missing()),
        Err(err) => {
            tracing::warn!(target: "gitquarry_webui::webui::repo::issues", repo = %repo_name, issue = number,
                error = %without_contents(&err), "could not load the time of the issue");
            None
        }
    };
    // Only the forms ask who is looking, and an archived repo gets none.
    let viewer = if config.archived {
        None
    } else {
        login::current_user(ctx, headers).await
    };
    let logged_in = viewer.is_some();
    let editing = view.edit && can_manage;
    let listed = tracker_client::list_milestones(tracker, &target.uid, &seen_by).await?;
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
    let mentions = resolve_number_mentions(ctx, target, &seen_by, repo_name, &bodies).await;
    let mut thread = ThreadMarkdown::of_issue(&mentions);
    let body_html = thread.render_with_tasks(&issue.body, &tasks);
    let (tasks_done, tasks_total) = markdown::task_counts(&issue.body);
    let comment_htmls: Vec<String> = comments.iter().map(|c| thread.render(&c.body)).collect();

    let merges = linked_merges::render(ctx, tracker, target, &seen_by, &issue, repo_name, locale).await;

    let open_children = super::open_children(&relations);
    let state = render_issue_actions(
        &issue,
        &config,
        can_manage && !editing,
        open_children.as_deref(),
        repo_name,
        &csrf_html,
        locale,
    );
    let shortcuts = super::shortcuts::Shortcuts {
        new: logged_in,
        search: false,
        edit: can_manage,
        pickers: can_manage && !editing,
        comment: logged_in && can_comment && !editing,
        submit: logged_in,
    };

    let writer = viewer.as_ref().filter(|_| !config.archived);
    // By uid, as signed: a name passes on once its account is deleted.
    let takes_part = can_moderate_comments
        || writer.is_some_and(|user| issue.participants().any(|signed| signed.is_of(&user.account())));
    // By uid, as above. Who may log is the tracker's to enforce.
    let assigned = writer.is_some_and(|user| {
        let account = user.account();
        issue.participants().skip(1).any(|signed| signed.is_of(&account))
    });
    let time_block = time::Time {
        time: time.as_ref(),
        writer,
        is_moderator: can_moderate_comments,
        can_log: writer.is_some() && (can_moderate_comments || assigned),
        number: issue.number,
        repo_name,
        csrf_html: &csrf_html,
        locale,
    }
    .render();

    // Secondary to the page as well.
    let told = match writer.filter(|_| !editing) {
        Some(user) => {
            let state = match tracker_client::subscription(tracker, &target.uid, &seen_by, number, &user.uid).await {
                Ok(Some(held)) => Some(held.state),
                Ok(None) => return Err(missing()),
                Err(err) => {
                    tracing::warn!(target: "gitquarry_webui::webui::repo::issues", repo = %repo_name, issue = number,
                        error = %without_contents(&err), "could not load what the reader is told of the issue");
                    None
                }
            };
            subscription::SubscriptionBlock {
                state,
                number: issue.number,
                repo_name,
                csrf_html: &csrf_html,
                locale,
            }
            .render()
        }
        None => html! {},
    };

    let questions = questions::Questions {
        questions: &asked.items,
        unreadable: asked.unreadable,
        writer,
        is_moderator: can_moderate_comments,
        locked: issue.locked,
        takes_part,
        number: issue.number,
        repo_name,
        csrf_html: &csrf_html,
        locale,
    };

    Ok(html! {
        div class="issue-layout" data-issue=(issue.number) data-repo=(repo_name) data-saved=(t::saved_notice(locale)) {
            (head::Head {
                issue: &issue,
                relations: &relations,
                choices: &choices,
                editing,
                can_manage,
                can_moderate: can_moderate_comments && !editing,
                repo_name,
                csrf_html: &csrf_html,
                locale,
            }
            .render())
            (sidebar::Sidebar {
                issue: &issue,
                config: &config,
                choices: &choices,
                state,
                time: time_block,
                subscription: told,
                milestones: &selectable_milestones,
                unreadable_milestones,
                milestone: milestone_title.as_ref(),
                can_manage: can_manage && !editing,
                can_mark: seen_by.sees_confidential() && !editing,
                repo_name,
                csrf_html: &csrf_html,
                locale,
            }
            .render())
            div class="issue-main" {
                @if editing {
                    (edit::render(&issue, repo_name, &csrf_html, locale))
                } @else {
                    (relations::render_alerts(&issue, &relations, &choices, repo_name, locale))
                    @if !issue.body.is_empty() {
                        div class="readme plain" { (PreEscaped(&body_html)) }
                    }
                    @if tasks_total > 0 {
                        p class="muted" id="issue-task-progress" { (t::task_progress(locale, tasks_done, tasks_total)) }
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
                    (relations::render_section(&issue, &relations, can_manage, repo_name, &csrf_html, locale))
                    (merges)
                    (questions.render())
                    (activity::Activity {
                        issue: &issue,
                        comments: &comments,
                        comment_htmls: &comment_htmls,
                        events: events.as_ref().map(|e| e.events.as_slice()),
                        partial,
                        unreadable: unreadable_comments + unreadable_events,
                        comments_only: view.comments_only,
                        questions: &questions,
                        viewer: viewer.as_ref(),
                        can_comment,
                        can_moderate_comments,
                        repo_name,
                        csrf_html: &csrf_html,
                        locale,
                    }
                    .render())
                }
                (super::shortcuts::help_panel(repo_name, shortcuts, locale))
                (composer::composer_script(locale))
            }
        }
    }
    .into_string())
}
