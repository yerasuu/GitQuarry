//! `/_api/v1/notifications`: what the token's owner was told of, kept by core in their
//! inbox ([`inbox`]).
//!
//! An inbox goes by what its account may read, and a token may be let into less, so
//! each notice is held to the token first: to its ceiling and permission on the repo,
//! as [`Gate`](super::Gate) holds a request about that repo, and to [`token_viewer`]
//! for a confidential issue. What doesn't pass is left out without a word, counts
//! included, and answers as what was never there when it is named.

use super::{require_scope, token_viewer, tracker_error, unavailable};
use crate::api::auth::{ApiPrincipal, Area};
use crate::api::cursor::{self, Page, PageRequest};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::parse_uid;
use crate::api::resource::Operation;
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::auth::entities::Permission;
use crate::domain::inbox::{self, MAX_NOTICES, Notice, ReadableNotice, TrackerFailed};
use crate::storage::entities::RepoConfig;
use crate::storage::uid::Uid;
use axum::Json;
use axum::extract::State;
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use gitquarry_wire::tracker::{NoticeReason, Viewer};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Serialize)]
struct NotificationBody {
    repo_uid: Uid,
    repo: String,
    issue: u64,
    title: String,
    confidential: bool,
    reason: NoticeReason,
    at: String,
    read: bool,
}

impl From<ReadableNotice> for NotificationBody {
    fn from(readable: ReadableNotice) -> Self {
        let ReadableNotice {
            notice,
            repo_name,
            title,
            confidential,
        } = readable;
        NotificationBody {
            repo_uid: notice.repo,
            repo: repo_name,
            issue: notice.number,
            title,
            confidential,
            reason: notice.reason,
            at: notice.at,
            read: notice.read,
        }
    }
}

#[derive(Debug, Serialize)]
struct NotificationPage {
    #[serde(flatten)]
    page: Page<NotificationBody>,
    /// Of every one the token is shown, whatever the page and the filter.
    unread: usize,
}

/// Whom the tracker answers for in the repo of `config` when the token asks to do `op`
/// there, `None` if it may not even read its issues.
async fn viewer(
    ctx: &AppContext,
    principal: &ApiPrincipal,
    op: Operation,
    (repo, config): (Uid, RepoConfig),
) -> anyhow::Result<Option<Viewer>> {
    if !principal.may_reach(Area::Tracker, &repo) {
        return Ok(None);
    }
    let permission = principal
        .permission_by_config(ctx, Area::Tracker, &repo, &config)
        .await?;
    if permission < Some(Permission::Reporter) {
        return Ok(None);
    }
    let viewer = token_viewer(ctx, principal, &repo, op).await;
    // Its cause is already in the log.
    viewer
        .map(Some)
        .map_err(|e| anyhow::anyhow!("whom a token reads as: {}", e.message()))
}

/// The notices this request may do `op` on, the newest first.
///
/// # Errors
///
/// `forbidden` without the permission for `op`, `tracker_unavailable` without
/// `[tracker]` or if it doesn't answer, `internal` on storage failures.
async fn notices(ctx: &AppContext, principal: &ApiPrincipal, op: Operation) -> Result<Vec<ReadableNotice>, ApiError> {
    require_scope(principal, op)?;
    if ctx.tracker.is_none() {
        return Err(unavailable());
    }
    let listed = inbox::list_as(ctx, principal.user(), |repo, config| {
        viewer(ctx, principal, op, (repo, config))
    });
    listed.await.map_err(|e| {
        if e.is::<TrackerFailed>() {
            tracker_error(&e)
        } else {
            ApiError::internal(&e)
        }
    })
}

/// `?unread=true` leaves out what was read.
fn unread_only(uri: &Uri) -> Result<bool, ApiError> {
    let mut wanted = false;
    for (key, value) in form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()) {
        if key == "unread" {
            wanted = match value.as_ref() {
                "true" | "1" => true,
                "false" | "0" => false,
                _ => {
                    return Err(ApiError::new(
                        ErrorCode::InvalidParameter,
                        "`unread` must be `true` or `false`",
                    ));
                }
            };
        }
    }
    Ok(wanted)
}

/// `GET /_api/v1/notifications[?unread=true]`: one page of what the token's owner was
/// told of, as far as the token may read it.
pub(in crate::api) async fn list_notifications(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    page: PageRequest,
    uri: Uri,
) -> Result<Response, ApiError> {
    require_scope(&principal, Operation::Read)?;
    let unread_only = unread_only(&uri)?;
    let scope = format!("notifications:{}:{unread_only}", principal.token().uid);
    let skip = page
        .position(&ctx.cipher, &scope)?
        .map(|position| {
            position
                .parse::<usize>()
                .map_err(|_| ApiError::new(ErrorCode::InvalidCursor, "the cursor is not valid for this listing"))
        })
        .transpose()?
        .unwrap_or(0);
    let mut notices = notices(&ctx, &principal, Operation::Read).await?;
    let unread = notices.iter().filter(|readable| !readable.notice.read).count();
    if unread_only {
        notices.retain(|readable| !readable.notice.read);
    }
    let end = skip.saturating_add(page.limit()).min(notices.len());
    let next_cursor = (end < notices.len())
        .then(|| cursor::seal(&ctx.cipher, &scope, &end.to_string()))
        .transpose()?;
    let items = notices
        .into_iter()
        .skip(skip)
        .take(page.limit())
        .map(NotificationBody::from)
        .collect();
    Ok(Json(NotificationPage {
        page: Page { items, next_cursor },
        unread,
    })
    .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    notifications: Vec<Named>,
}

/// A notification by what a listing said of it. `at` is in it so that what happened
/// since stays unread.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Named {
    repo_uid: String,
    issue: u64,
    at: String,
}

#[derive(Debug, Serialize)]
struct Marked {
    marked: usize,
}

/// `POST /_api/v1/notifications/read`: marks those named as read. One the token may not
/// see, one that isn't there and one already read count alike: as not marked.
pub(in crate::api) async fn mark_notifications_read(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    require_scope(&principal, Operation::Write)?;
    let (ctx, principal) = (&*ctx, &principal);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            let input: ReadInput = parse(&body)?;
            if input.notifications.len() > MAX_NOTICES {
                return Err(ApiError::new(
                    ErrorCode::InvalidParameter,
                    format!("`notifications` takes at most {MAX_NOTICES}"),
                ));
            }
            let named: Vec<(Uid, u64, String)> = input
                .notifications
                .into_iter()
                .map(|named| Some((parse_uid(&named.repo_uid)?, named.issue, named.at)))
                .collect::<Option<_>>()
                .ok_or_else(|| ApiError::new(ErrorCode::InvalidParameter, "`repo_uid` must be the uid of a repo"))?;
            let seen: Vec<Notice> = notices(ctx, principal, Operation::Write)
                .await?
                .into_iter()
                .map(|readable| readable.notice)
                .filter(|notice| !notice.read)
                .filter(|notice| {
                    named
                        .iter()
                        .any(|(repo, issue, at)| notice.repo == *repo && notice.number == *issue && notice.at == *at)
                })
                .collect();
            if mode == Mode::Apply && !seen.is_empty() {
                inbox::mark_read(ctx, principal.user(), &seen)
                    .await
                    .map_err(|e| ApiError::internal(&e))?;
            }
            Ok(Json(Marked { marked: seen.len() }).into_response())
        })
        .await;
    Ok(response)
}
