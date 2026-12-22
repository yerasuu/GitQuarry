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
use crate::webui::{AppError, csrf_field, url_encode};
use axum::http::HeaderMap;
use detail::render_issue_actions;
use fields::{FieldChoices, IssueField};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{IssueStatus, IssueSummary};
use maud::{Markup, PreEscaped, html};
use templates::NewIssueTemplates;

mod detail;
mod fields;
mod list;
mod saved_filters;
mod shortcuts;
mod sidebar;
mod timeline;

pub use detail::render_issue_detail;
pub(in crate::webui::repo) use detail::render_mentioned_in;
pub use list::{IssueListQuery, IssueSort, render_issues_list};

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

/// A GET form (linkable/bookmarkable, unlike the settings tab's POST
/// forms) — same shape as `pulls::render_new_pull_form`, minus the
/// branch-picking fields an issue has no use for.
/// `templates` carries `ISSUE_TEMPLATE.md`'s content from the repo's default
/// branch, if the file exists, and the `.gitquarry/ISSUE_TEMPLATE/*.md`
/// choices with the one picked: either pre-fills the body textarea (the picked
/// one also the title), editable/clearable before submit like any other
/// pre-filled form field, never enforced at the handler.
/// `draft` is the submitted values to redisplay after a rejected
/// `POST /_issues` (empty title, unknown priority, ...) — all empty for the
/// plain GET landing, same shape `template` already prefilled `body` with
/// before the form could fail. `error`, if `Some`, is that rejection's
/// message.
pub fn render_new_issue_form(
    repo_name: &str,
    templates: &NewIssueTemplates<'_>,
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
    let prefill = templates
        .selected
        .map(|t| t.body.as_str())
        .or(templates.legacy)
        .unwrap_or("");
    let title = match (title.is_empty(), templates.selected.and_then(|t| t.title.as_deref())) {
        (true, Some(prefix)) => prefix,
        _ => title,
    };
    html! {
        h2 class="tracker-title" { (t::new_issue_heading(locale)) }
        @if !templates.list.is_empty() {
            p id="issue-template-select" {
                (t::issue_template_label(locale))
                @for template in templates.list {
                    " "
                    a id=(format!("issue-template-{}", template.id))
                        class=(if templates.selected.is_some_and(|s| s.id == template.id) { "btn active" } else { "btn" })
                        href=(format!("/{}?view=new_issue&template={}", url_encode(repo_name), url_encode(&template.id)))
                        title=[template.about.as_deref()] { (template.name) }
                }
            }
        }
        @if let Some(msg) = error {
            p class="alert alert-err" role="alert" { (msg) }
        }
        form method="post" action="/_issues" {
            (PreEscaped(csrf_field(headers)))
            input type="hidden" name="repo" value=(repo_name);
            div class="field" {
                label for="issue-title" { (t::title_label(locale)) }
                input id="issue-title" name="title" size="40" value=(title);
            }
            div class="field" {
                label for="issue-body" { (t::body_label(locale)) }
                (composer::composer_textarea("issue-body", repo_name, if body.is_empty() { prefill } else { body }, locale))
            }
            (choices.select(IssueField::Priority, "issue", priority, locale))
            (choices.select(IssueField::Kind, "issue", kind, locale))
            p { button type="submit" { (t::create_issue_button(locale)) } }
        }
        (shortcuts::help_panel(repo_name, shortcuts::Shortcuts { new: true, search: false, edit: false }, locale))
        (composer::composer_script())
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

/// [`render_body`] for the issue's own body, whose task boxes post a toggle.
async fn render_issue_body(
    ctx: &AppContext,
    target: &ResolvedRepo,
    repo_name: &str,
    tasks: &crate::webui::markdown::TaskBoxes<'_>,
    body: &str,
) -> String {
    let mentions = super::components::resolve_number_mentions(ctx, target, repo_name, body).await;
    crate::webui::markdown::render_with_tasks(body, &mentions, tasks)
}

mod composer;
mod handlers;
pub(super) mod templates;

pub(crate) use handlers::{
    handler_bulk_post, handler_close_post, handler_comment_delete_post, handler_comment_edit_post,
    handler_comment_post, handler_create_post, handler_edit_post, handler_field_post, handler_filter_delete_post,
    handler_filter_save_post, handler_issues_suggest, handler_lock_post, handler_pin_post, handler_preview_post,
    handler_relations_post, handler_reopen_post, handler_task_post, handler_transition_post, handler_users_suggest,
};
