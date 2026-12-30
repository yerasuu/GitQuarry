//! The `/_issues*` mutation handlers the views in [`super`] POST to.
//! Top-level routes, not nested under the repo's own `/{*repo}` path — see
//! [`super`]'s own doc comment on why.

use crate::webui::repo::require_writable_repo;
use crate::webui::{AppError, tracker_client};
use axum::http::{HeaderMap, StatusCode};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::entities::{Permission, User};
use gitquarry_core::validate;
use gitquarry_i18n::Locale;

mod bulk;
mod comments;
mod create;
mod edit;
mod field;
mod filters;
mod moderation;
mod preview;
mod relations;
mod status;
mod subtasks;
mod suggest;
mod task;

pub(crate) use bulk::handler_bulk_post;
pub(crate) use comments::{handler_comment_delete_post, handler_comment_edit_post, handler_comment_post};
pub(crate) use create::handler_create_post;
pub(crate) use edit::handler_edit_post;
pub(crate) use field::handler_field_post;
pub(crate) use filters::{handler_filter_delete_post, handler_filter_save_post};
pub(crate) use moderation::{handler_lock_post, handler_pin_post};
pub(crate) use preview::handler_preview_post;
pub(super) use relations::LinkKind;
pub(in crate::webui::repo) use relations::parse_issue_numbers;
pub(crate) use relations::{handler_link_add_post, handler_link_remove_post};
pub(crate) use status::{handler_close_post, handler_reopen_post, handler_transition_post};
pub(crate) use subtasks::{handler_subtask_add_post, handler_subtask_create_post};
pub(crate) use suggest::{handler_issues_suggest, handler_users_suggest};
pub(crate) use task::handler_task_post;

use super::{NewIssueDraft, can_manage, fields, open_children, render_issue_actions, render_new_issue_form};

fn tracker_unavailable(locale: Locale) -> AppError {
    AppError::service_unavailable(anyhow::anyhow!(
        "{}",
        gitquarry_i18n::shared::tracker::tracker_not_configured(locale)
    ))
}

/// What tracker found wrong with the form's own values goes back to the page
/// holding it; anything else is [`tracker_client::app_error`]'s.
fn refused(headers: &HeaderMap, to: &str, e: anyhow::Error) -> AppError {
    let invalid = e
        .downcast_ref::<tracker_client::TrackerRefusal>()
        .is_some_and(|refusal| refusal.status == StatusCode::BAD_REQUEST);
    if invalid {
        AppError::flash_back(headers, to, e)
    } else {
        tracker_client::app_error(e)
    }
}

/// Resolves `repo` and checks the caller can actually see it — same
/// reasoning as `pulls::handlers::resolve_target`: filing or commenting on
/// an issue needs only view access, but these are top-level routes that
/// `handler_repo`'s own [`can_view_repo`](crate::webui::repo::can_view_repo) gate never runs in front of, so
/// the check has to happen here or not at all. Close/reopen/edit check the
/// issue's own author-or-`Developer` bar on top of this, via
/// [`require_manage_permission`] below. A rejection is 404, not 403, so a
/// refused write doesn't confirm that a private repo exists.
async fn resolve_target(
    ctx: &AppContext,
    headers: &HeaderMap,
    repo: &str,
    locale: Locale,
) -> Result<(ResolvedRepo, String), AppError> {
    let name = validate::sanitize_path(repo).map_err(AppError::bad_request)?;
    let not_found = || {
        AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::repo_not_found(locale, &name)
        ))
    };
    let Some(resolved) = ctx.resolve_repo(&name).await? else {
        return Err(not_found());
    };
    let (config, _etag) = resolved.remote.get_repo_config().await?;
    require_writable_repo(ctx, headers, &name, &config, locale).await?;
    Ok((resolved, name))
}

/// `Err` if `number` doesn't exist, or `me` is neither its author nor
/// `Developer`+ on `repo_name` — same shape as
/// `pulls::handlers::require_manage_permission`.
async fn require_manage_permission(
    ctx: &AppContext,
    me: &User,
    target: &ResolvedRepo,
    repo_name: &str,
    number: u64,
    locale: Locale,
) -> Result<(), AppError> {
    let Some(tracker) = &ctx.tracker else {
        return Err(tracker_unavailable(locale));
    };
    let Some(issue) = tracker_client::get_issue(tracker, &target.uid, number).await? else {
        return Err(AppError::not_found(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::tracker::issue_not_found(locale, number)
        )));
    };
    if issue.author == me.username {
        return Ok(());
    }
    let perm =
        gitquarry_core::auth::access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, me, repo_name)
            .await?;
    if perm < Some(Permission::Developer) {
        return Err(AppError::forbidden(anyhow::anyhow!(
            "{}",
            gitquarry_i18n::shared::repo::write_permission_required(locale)
        )));
    }
    Ok(())
}

/// Whether `me` is `Developer`+ on `repo_name`: what tracker wants to know,
/// as `is_moderator`, to moderate comments and to lock or pin an issue.
async fn is_developer(ctx: &AppContext, me: &User, repo_name: &str) -> Result<bool, AppError> {
    let perm =
        gitquarry_core::auth::access::effective_permission_for_user(ctx.backend().as_ref(), &ctx.cipher, me, repo_name)
            .await?;
    Ok(perm >= Some(Permission::Developer))
}
