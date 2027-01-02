//! `/_api/v1/repos/{uid}/tracker…`: the issue tracker's half of the API
//! (tracker plan #531, section G), answered by core over `gitquarry-tracker`'s
//! loopback API through [`crate::tracker_client`].
//!
//! What the issues can be, their labels, states, priorities and kinds, and the
//! board's columns take another permission and another gate, [`settings::Gate`].
//!
//! Every other endpoint here opens a [`Gate`] first. It checks the token's
//! `issues` permission, then the repo under [`Area::Tracker`], whose ceiling
//! is independent of the others, so an `issues:write` token files issues on a
//! repo it can't push to; then that `[tracker]` is configured at all. A
//! repo the token can't read is `not_found` before the tracker is asked
//! anything, as everywhere else in the API. A token confined to paths in
//! the repo is not refused: issues aren't tree paths.
//!
//! Neither such a token nor one with `issues` alone can read the repo's
//! merge requests, so nothing here gives it the number of one (see
//! [`Gate::reads_merge_requests`]): the number is left out of a close, a
//! close reason or a board card, and so is the whole of an event that says
//! nothing else. It can't put one on the board by number either, since the
//! answer would say whether it exists. What people wrote in a title, body, comment or note is
//! answered as written.
//!
//! A confidential issue is left out by the tracker for whoever may not see it,
//! which for a token [`token_viewer`] decides.
//!
//! What tracker answers is mapped by [`tracker_error`]: its refusals keep
//! their meaning (`invalid_parameter`, `not_found`, `forbidden`,
//! `edit_conflict`, `limit_reached`), and everything else about the call, tracker's own
//! failures included, is `tracker_unavailable`.
//!
//! Tracker records whatever `actor` a write names, so the only actor core
//! ever sends is [`Gate::actor`]: the token owner's username, never a
//! value from the request.

mod board;
mod columns;
mod issues;
mod milestones;
mod notifications;
mod settings;

pub(in crate::api) use board::{add_card, move_card, remove_card, view_board};
pub(in crate::api) use columns::{add_column, edit_column, list_columns, remove_column};
pub(in crate::api) use issues::{
    MAX_OPERATIONS, Status, add_comment, answer_question, ask_question, batch, close, create, delete_comment,
    delete_time, edit, edit_comment, edit_related, edit_time, kinds, list, list_comments, list_merges, list_questions,
    list_related, list_repo_questions, list_time, log_time, reassign_question, reopen, set_subscription, timeline,
    view, view_subscription, withdraw_question,
};
pub(in crate::api) use milestones::{
    close_milestone, create_milestone, edit_milestone, list_milestones, reopen_milestone, view_milestone,
};

pub(in crate::api) use notifications::{list_notifications, mark_notifications_read};
pub(in crate::api) use settings::{update_settings, view_settings};

use super::audit;
use super::auth::{ApiPrincipal, Area};
use super::error::{ApiError, ErrorCode};
use super::merges;
use super::repos::{RepoUid, Target, archived, repo};
use super::resource::{self, Operation};
use crate::app::{AppContext, TrackerLink};
use crate::auth::access;
use crate::auth::entities::Permission;
use crate::auth::token_permissions::{Level, Subject};
use crate::storage::uid::Uid;
use crate::tracker_client::{self, TrackerRefusal};
use axum::Json;
use axum::extract::State;
use axum::http::Uri;
use gitquarry_wire::tracker::{TimeQuery, TrackerErrorCode, Viewer};
use reqwest::StatusCode;
use serde::Serialize;
use std::sync::Arc;

const LOG_TARGET: &str = "gitquarry_core::api::tracker";

fn unavailable() -> ApiError {
    ApiError::new(ErrorCode::TrackerUnavailable, "this instance has no issue tracker")
}

/// What `e`, from a [`tracker_client`] call made for this request, answers.
/// Only a refusal tracker wrote for the requester keeps its message; the
/// rest is logged here, since it can name tracker's address or core's own.
pub(in crate::api) fn tracker_error(e: &anyhow::Error) -> ApiError {
    let Some(refusal) = e.downcast_ref::<TrackerRefusal>() else {
        tracing::error!(target: LOG_TARGET, error = %format!("{e:#}"), "call to gitquarry-tracker failed");
        return ApiError::new(ErrorCode::TrackerUnavailable, "the issue tracker didn't answer");
    };
    let code = match (refusal.status, refusal.code) {
        (StatusCode::CONFLICT, Some(TrackerErrorCode::EditConflict)) => ErrorCode::EditConflict,
        (StatusCode::CONFLICT, Some(TrackerErrorCode::LimitReached)) => ErrorCode::LimitReached,
        (StatusCode::BAD_REQUEST, _) => ErrorCode::InvalidParameter,
        (StatusCode::NOT_FOUND, _) => ErrorCode::NotFound,
        (StatusCode::FORBIDDEN, Some(TrackerErrorCode::Archived)) => return archived(),
        (StatusCode::FORBIDDEN, _) => ErrorCode::Forbidden,
        // A 401 or an uncoded 409 is tracker's token layer refusing core's
        // own internal token or wire version: a deploy fault, not the
        // caller's, and its message is for the operator.
        _ => {
            tracing::error!(
                target: LOG_TARGET,
                status = %refusal.status,
                code = ?refusal.code,
                error = %refusal.message,
                "gitquarry-tracker refused core's call"
            );
            return ApiError::new(
                ErrorCode::TrackerUnavailable,
                "the issue tracker refused this server's call",
            );
        }
    };
    ApiError::new(code, refusal.message.clone())
}

fn require_scope(principal: &ApiPrincipal, op: Operation) -> Result<(), ApiError> {
    if principal.scope_ceiling(Area::Tracker) >= Some(op.needs()) {
        return Ok(());
    }
    let needed = match op {
        Operation::Read => "issues:read",
        Operation::Write | Operation::Admin => "issues:write",
    };
    let hint = format!("use a token with `{needed}`; no other permission reaches the tracker");
    Err(ApiError::new(ErrorCode::Forbidden, format!("this needs the `{needed}` permission")).with_hint(hint))
}

/// The tracker, for an endpoint of another area that already checked what the
/// token's owner may do on `uid`: here only the token is held to `op`, so the
/// author of a merge request who can't write to the repo still edits its links.
///
/// # Errors
///
/// `forbidden` for a token whose permissions or ceiling fall short,
/// `tracker_unavailable` without `[tracker]`, `internal` on storage failures.
pub(in crate::api) async fn link_for<'a>(
    ctx: &'a AppContext,
    principal: &ApiPrincipal,
    uid: &Uid,
    op: Operation,
) -> Result<&'a TrackerLink, ApiError> {
    require_scope(principal, op)?;
    let ceiling = principal.ceiling(ctx, Area::Tracker, uid).await;
    if ceiling.map_err(|e| ApiError::internal(&e))? < Some(op.needs()) {
        return Err(
            ApiError::new(ErrorCode::Forbidden, "this token does not allow that on this repo")
                .with_hint("its ceiling on the repo is too low"),
        );
    }
    ctx.tracker.as_ref().ok_or_else(unavailable)
}

/// Whom the tracker answers for when a token asks to do `op` on the repo `uid`.
///
/// Without both `issues` and `confidential_issues` at the level of `op` it is
/// nobody, the token's owner neither: it would otherwise read the confidential
/// issues they take part in without anybody having granted it any. So a token that
/// only reads them finds none to write to. With both it is the owner, shown every
/// one only while the token's ceiling on the repo is `Developer` too.
///
/// # Errors
///
/// `internal` on storage failures.
pub(in crate::api) async fn token_viewer(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    uid: &Uid,
    op: Operation,
) -> Result<Viewer, ApiError> {
    let level = match op {
        Operation::Read => Level::Read,
        Operation::Write | Operation::Admin => Level::Write,
    };
    if !principal.may(Subject::Issues, level) || !principal.may(Subject::ConfidentialIssues, level) {
        return Ok(Viewer::public());
    }
    let (backend, user) = (ctx.backend(), principal.user());
    let ceiling = access::token_ceiling(backend.as_ref(), &ctx.cipher, principal.token(), uid)
        .await
        .map_err(|e| ApiError::internal(&e))?;
    match ceiling {
        None => Ok(Viewer::public()),
        Some(ceiling) if ceiling < Permission::Developer => Ok(Viewer::account(user.uid.clone(), false)),
        Some(_) => access::session_viewer(backend.as_ref(), &ctx.cipher, user, uid)
            .await
            .map_err(|e| ApiError::internal(&e)),
    }
}

/// Whether the answer is asked for the time logged, by `?time=true`. It is left out by
/// default, as adding it up takes reading every entry, and a damaged one or a failure
/// there must not cost the read of an issue or a milestone that didn't ask.
///
/// # Errors
///
/// `invalid_parameter` for anything but a boolean.
fn wants_time(uri: &Uri) -> Result<bool, ApiError> {
    let mut wanted = false;
    for (key, value) in form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()) {
        if key != "time" {
            continue;
        }
        wanted = match value.as_ref() {
            "true" | "1" => true,
            "false" | "0" => false,
            _ => {
                return Err(ApiError::new(
                    ErrorCode::InvalidParameter,
                    "`time` must be `true` or `false`",
                ));
            }
        };
    }
    Ok(wanted)
}

/// A repo whose tracker the request may use, and how to reach it.
struct Gate<'a> {
    link: &'a TrackerLink,
    target: Target,
    /// Whom the tracker's answers are for.
    viewer: Viewer,
    /// The lower of the owner's permission and the token's tracker ceiling.
    permission: Permission,
    /// Whether an answer may give the number of one of the repo's merge
    /// requests.
    reads_merge_requests: bool,
}

impl<'a> Gate<'a> {
    /// Checks, in order, that the token holds an `issues` permission reaching
    /// `op`, that it may do `op` on the repo in the tracker area, and that
    /// the instance has a tracker, so a caller learns of a missing tracker
    /// only about a repo it could use one on.
    ///
    /// # Errors
    ///
    /// `forbidden` for a token whose permissions or ceiling fall short,
    /// `not_found` for a repo it can't read, `tracker_unavailable` without
    /// `[tracker]`, `internal` on storage failures.
    async fn open(
        ctx: &'a AppContext,
        principal: &ApiPrincipal,
        uid: RepoUid,
        op: Operation,
    ) -> Result<Gate<'a>, ApiError> {
        Gate::open_at(ctx, principal, uid, op, op).await
    }

    /// [`Self::open`] for asking, answering and withdrawing a question, and for
    /// logging time and changing what was logged, and nothing else: the token needs
    /// its permission to write, as for any change, but on the repo it is enough to
    /// read it. Nothing here says that the token's owner may do any of them: the
    /// tracker decides that, by the uid of the account.
    ///
    /// # Errors
    ///
    /// As [`Self::open`].
    async fn open_for_reader(
        ctx: &'a AppContext,
        principal: &ApiPrincipal,
        uid: RepoUid,
    ) -> Result<Gate<'a>, ApiError> {
        Gate::open_at(ctx, principal, uid, Operation::Write, Operation::Read).await
    }

    /// `op` is what the token's own permissions have to reach, `on_repo` what the
    /// request has to on the repo.
    async fn open_at(
        ctx: &'a AppContext,
        principal: &ApiPrincipal,
        uid: RepoUid,
        op: Operation,
        on_repo: Operation,
    ) -> Result<Gate<'a>, ApiError> {
        require_scope(principal, op)?;
        let (target, permission) = repo(ctx, principal, Area::Tracker, uid, on_repo).await?;
        let link = ctx.tracker.as_ref().ok_or_else(unavailable)?;
        let reads_merge_requests = merges::may_read(ctx, principal, &target.resolved.uid).await?;
        let viewer = token_viewer(ctx, principal, &target.resolved.uid, op).await?;
        Ok(Gate {
            link,
            target,
            viewer,
            permission,
            reads_merge_requests,
        })
    }

    /// Whether the tracker is told that who asks is a moderator, who reads and changes
    /// some of what is somebody else's.
    fn is_moderator(&self) -> bool {
        self.permission >= Permission::Developer
    }

    /// Whom the detail of an issue's time is told to, by the account's uid:
    /// [`Self::viewer`] names nobody for a token without the permission for
    /// confidential issues. Not by [`Self::is_moderator`], which is never so for a
    /// token that only reads: as in [`token_viewer`], what counts is the ceiling on the
    /// repo and what the owner may do there.
    ///
    /// # Errors
    ///
    /// `internal` on storage failures.
    async fn time_reader(&self, ctx: &AppContext, principal: &ApiPrincipal) -> Result<TimeQuery, ApiError> {
        let (backend, user) = (ctx.backend(), principal.user());
        let (backend, cipher, repo_uid) = (backend.as_ref(), &ctx.cipher, &self.target.resolved.uid);
        let ceiling = access::token_ceiling(backend, cipher, principal.token(), repo_uid)
            .await
            .map_err(|e| ApiError::internal(&e))?;
        let needed = Some(Permission::Developer);
        let is_moderator = ceiling >= needed && {
            let config = Some(&self.target.config);
            access::permission_by_config(backend, cipher, user, &self.target.full_name, repo_uid, config)
                .await
                .map_err(|e| ApiError::internal(&e))?
                >= needed
        };
        Ok(TimeQuery {
            uid: Some(user.uid.clone()),
            is_moderator,
        })
    }

    /// The `actor` of every loopback write this request makes.
    fn actor<'p>(&self, principal: &'p ApiPrincipal) -> &'p str {
        &principal.user().username
    }

    /// Records a tracker write this request made, as the token owner's,
    /// with `target` such as `#12` after the repo's name.
    async fn record(
        &self,
        ctx: &AppContext,
        principal: &ApiPrincipal,
        action: &str,
        target: &str,
        detail: Option<String>,
    ) {
        let target = format!("{}{target}", self.target.full_name);
        audit::record(ctx, principal, action, &self.target.resolved.uid, &target, detail).await;
    }
}

/// The answer of `GET /repos/{uid}/tracker`.
#[derive(Debug, Serialize)]
pub(in crate::api) struct TrackerBody {
    repo_uid: Uid,
    permission: Permission,
    can: Vec<Operation>,
}

/// `GET /_api/v1/repos/{uid}/tracker`: that the repo's tracker answers,
/// and what this token may do there.
pub(in crate::api) async fn status(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
) -> Result<Json<TrackerBody>, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    tracker_client::health(gate.link).await.map_err(|e| tracker_error(&e))?;
    let Gate { target, permission, .. } = gate;
    Ok(Json(TrackerBody {
        repo_uid: target.resolved.uid,
        permission,
        can: resource::can(Some(permission)),
    }))
}
