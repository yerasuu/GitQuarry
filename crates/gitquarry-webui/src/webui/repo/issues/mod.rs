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
use crate::webui::AppError;
use axum::http::HeaderMap;
pub(in crate::webui::repo) use fields::{FieldChoices, IssueField};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::entities::RepoConfig;
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use gitquarry_wire::tracker::{IssueStatus, IssueSummary, Viewer};
use maud::{Html, html};
use subtasks::open_children;

mod detail;
mod dialog;
mod fields;
mod linked_merges;
mod list;
mod new;
mod notifications;
mod pending;
mod saved_filters;
mod shortcuts;
mod sidebar;
mod subtasks;
mod timeline;
mod when;

pub(in crate::webui::repo) use detail::render_mentioned_in;
pub use detail::{IssueView, render_issue_detail};
pub(in crate::webui::repo) use dialog::TaskDialog;
pub use list::{IssueListQuery, render_issues_list};
pub(in crate::webui::repo) use new::default_kind_under;
pub use new::{NewIssueDraft, NewIssuePage, open_milestones, render_new_issue_form};
pub(crate) use notifications::{handler_notifications_get, handler_notifications_read_post, nav_link};
pub(in crate::webui::repo) use pending::PendingQuestions;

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

/// Nothing for an issue that isn't confidential.
pub(in crate::webui::repo) fn confidential_badge(confidential: bool, locale: Locale) -> Html {
    html! {
        @if confidential {
            " " span class="badge warn" title=(t::confidential_hint(locale)) { (t::confidential_badge(locale)) }
        }
    }
}

/// `true` if the current session can edit/close/reopen this issue: its own
/// author, or `Developer`+ on the repo — same bar and same "the mutation
/// handlers re-check this themselves" reasoning as
/// `pulls::can_manage`.
async fn can_manage(
    ctx: &AppContext,
    headers: &HeaderMap,
    repo_name: &str,
    issue: &IssueSummary,
) -> Result<bool, AppError> {
    let Some(user) = login::current_user(ctx, headers).await else {
        return Ok(false);
    };
    if issue.signature().is_of(&user.account()) {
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

/// One body on its own, as the composer previews it, rendered the way the
/// thread renders it: resolve the `#123` mentions, then render.
async fn render_body(ctx: &AppContext, target: &ResolvedRepo, viewer: &Viewer, repo_name: &str, body: &str) -> String {
    let mentions = super::components::resolve_number_mentions(ctx, target, viewer, repo_name, &[body]).await;
    crate::webui::markdown::render_issue_text(body, &mentions)
}

mod handlers;
pub(super) mod templates;

pub(in crate::webui::repo) use handlers::parse_issue_numbers;
pub(crate) use handlers::{
    handler_bulk_post, handler_close_post, handler_comment_delete_post, handler_comment_edit_post,
    handler_comment_post, handler_confidential_post, handler_create_post, handler_edit_post, handler_field_post,
    handler_filter_delete_post, handler_filter_save_post, handler_issues_suggest, handler_link_add_post,
    handler_link_remove_post, handler_lock_post, handler_pin_post, handler_preview_post, handler_question_answer_post,
    handler_question_ask_post, handler_question_reassign_post, handler_question_withdraw_post, handler_reopen_post,
    handler_subscription_post, handler_subtask_add_post, handler_subtask_create_post, handler_task_post,
    handler_time_delete_post, handler_time_edit_post, handler_time_log_post, handler_transition_post,
    handler_users_suggest,
};
