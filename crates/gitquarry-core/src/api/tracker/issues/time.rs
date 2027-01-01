use super::questions::actor;
use super::{IssueNumber, NoFields, answer, no_such_issue, segment};
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::{self, PageRequest};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::RepoUid;
use crate::api::resource::Operation;
use crate::api::tracker::{Gate, tracker_error};
use crate::api::write::{Mode, WriteRequest, parse};
use crate::app::AppContext;
use crate::tracker_client;
use crate::validate;
use axum::Json;
use axum::extract::{FromRequestParts, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use gitquarry_wire::tracker::{DeleteTimeRequest, EditTimeRequest, LogTimeRequest, TimeEntryDto};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::sync::Arc;

/// One entry as the API answers it, which names people by username alone, as an
/// issue does.
#[derive(Debug, Serialize)]
struct EntryBody {
    /// `None` only in the dry run of logging it.
    id: Option<String>,
    issue: u64,
    user: String,
    minutes: u32,
    day: String,
    note: String,
    created_at: String,
    edited_at: Option<String>,
}

impl From<TimeEntryDto> for EntryBody {
    fn from(entry: TimeEntryDto) -> Self {
        EntryBody {
            id: (!entry.id.is_empty()).then_some(entry.id),
            issue: entry.issue,
            user: entry.person.username,
            minutes: entry.minutes,
            day: entry.day,
            note: entry.note,
            created_at: entry.created_at,
            edited_at: entry.edited_at,
        }
    }
}

/// The totals are of everybody's time, whatever entries the token is given.
#[derive(Debug, Serialize)]
struct TimePage {
    time_spent: u64,
    time_estimate: Option<u32>,
    items: Vec<EntryBody>,
    next_cursor: Option<String>,
    /// Entries that `time_spent` lacks too.
    unreadable: usize,
}

fn no_such_entry() -> ApiError {
    ApiError::new(ErrorCode::NotFound, "no such time entry on this issue")
        .with_hint("list those the token may read with `GET /_api/v1/repos/{uid}/issues/{number}/time`")
}

/// The `{time_id}` segment, which the tracker mints in the shape of a comment's.
pub(in crate::api) struct TimeId(Option<String>);

impl TimeId {
    fn get(self) -> Result<String, ApiError> {
        self.0.ok_or_else(no_such_entry)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for TimeId {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let valid = |raw: &str| validate::validate_issue_comment_id(raw).is_ok();
        Ok(TimeId(segment(parts, state, "time_id", valid).await))
    }
}

/// `GET /_api/v1/repos/{uid}/issues/{number}/time`: the totals, and one page of the
/// entries the token may read, in the order they were logged. The tracker leaves out
/// the rest, so nothing here but the total says that there are more.
pub(in crate::api) async fn list_time(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    page: PageRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    let number = number.get()?;
    let repo_uid = &gate.target.resolved.uid;
    let scope = format!("issues.time:{}:{repo_uid}:{number}", principal.token().uid);
    let skip = page
        .position(&ctx.cipher, &scope)?
        .map(|position| {
            position
                .parse::<usize>()
                .map_err(|_| ApiError::new(ErrorCode::InvalidCursor, "the cursor is not valid for this listing"))
        })
        .transpose()?
        .unwrap_or(0);
    let reader = gate.time_reader(&ctx, &principal).await?;
    let time = tracker_client::issue_time(gate.link, repo_uid, &gate.viewer, number, &reader)
        .await
        .map_err(|e| tracker_error(&e))?
        .ok_or_else(no_such_issue)?;
    let total = time.entries.len();
    let end = skip.saturating_add(page.limit()).min(total);
    let next_cursor = (end < total)
        .then(|| cursor::seal(&ctx.cipher, &scope, &end.to_string()))
        .transpose()?;
    Ok(Json(TimePage {
        time_spent: time.spent,
        time_estimate: time.estimate,
        items: time
            .entries
            .into_iter()
            .skip(skip)
            .take(page.limit())
            .map(EntryBody::from)
            .collect(),
        next_cursor,
        unreadable: time.unreadable,
    })
    .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogInput {
    minutes: u32,
    day: String,
    #[serde(default)]
    note: String,
}

/// `POST /_api/v1/repos/{uid}/issues/{number}/time`: logs time of the token's owner's
/// own, never anybody else's. The tracker holds whoever isn't a developer to being
/// assigned to the issue, by the account's uid, and the values to their bounds.
pub(in crate::api) async fn log_time(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open_for_reader(&ctx, &principal, uid).await?;
    let number = number.get()?;
    let (ctx, principal, gate) = (&*ctx, &principal, &gate);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            gate.target.require_unarchived()?;
            let input: LogInput = parse(&body)?;
            let request = LogTimeRequest {
                actor: actor(gate, principal),
                minutes: input.minutes,
                day: input.day,
                note: input.note,
                dry_run: mode == Mode::DryRun,
            };
            let repo_uid = &gate.target.resolved.uid;
            let entry = tracker_client::log_time(ctx, gate.link, repo_uid, &gate.viewer, number, &request)
                .await
                .map_err(|e| tracker_error(&e))?;
            if mode == Mode::DryRun {
                return Ok(Json(EntryBody::from(entry)).into_response());
            }
            let detail = Some(format!("time {}", entry.id));
            gate.record(ctx, principal, "issue.time.log", &format!("#{number}"), detail)
                .await;
            answer(StatusCode::CREATED, &EntryBody::from(entry), None)
        })
        .await;
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditInput {
    minutes: Option<u32>,
    day: Option<String>,
    /// `""` clears it.
    note: Option<String>,
}

/// `PATCH /_api/v1/repos/{uid}/issues/{number}/time/{time_id}`: the fields given, the
/// rest left as stored, of an entry of the token's owner's own, whether or not they
/// could still log one.
pub(in crate::api) async fn edit_time(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    id: TimeId,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open_for_reader(&ctx, &principal, uid).await?;
    let (number, id) = (number.get()?, id.get()?);
    let (ctx, principal, gate, id) = (&*ctx, &principal, &gate, &id);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            gate.target.require_unarchived()?;
            let input: EditInput = parse(&body)?;
            let request = EditTimeRequest {
                actor: actor(gate, principal),
                minutes: input.minutes,
                day: input.day,
                note: input.note,
                dry_run: mode == Mode::DryRun,
            };
            let repo_uid = &gate.target.resolved.uid;
            let entry = tracker_client::edit_time(gate.link, repo_uid, &gate.viewer, (number, id), &request)
                .await
                .map_err(|e| tracker_error(&e))?;
            if mode == Mode::Apply {
                let detail = Some(format!("time {id}"));
                gate.record(ctx, principal, "issue.time.edit", &format!("#{number}"), detail)
                    .await;
            }
            Ok(Json(EntryBody::from(entry)).into_response())
        })
        .await;
    Ok(response)
}

/// `DELETE /_api/v1/repos/{uid}/issues/{number}/time/{time_id}`: an entry of the
/// token's owner's own or, for a developer, anybody's, answered as it was. The audit
/// entry says whose, by uid too: the name may pass to another account.
pub(in crate::api) async fn delete_time(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    id: TimeId,
    write: WriteRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open_for_reader(&ctx, &principal, uid).await?;
    let (number, id) = (number.get()?, id.get()?);
    let (ctx, principal, gate, id) = (&*ctx, &principal, &gate, &id);
    let response = write
        .run(ctx, principal, |mode, body| async move {
            gate.target.require_unarchived()?;
            parse::<NoFields>(&body)?;
            let request = DeleteTimeRequest {
                actor: actor(gate, principal),
                dry_run: mode == Mode::DryRun,
            };
            let repo_uid = &gate.target.resolved.uid;
            let entry = tracker_client::delete_time(gate.link, repo_uid, &gate.viewer, (number, id), &request)
                .await
                .map_err(|e| tracker_error(&e))?;
            if mode == Mode::Apply {
                let detail = Some(format!("time {id} of {} ({})", entry.person.username, entry.person.uid));
                gate.record(ctx, principal, "issue.time.delete", &format!("#{number}"), detail)
                    .await;
            }
            Ok(Json(EntryBody::from(entry)).into_response())
        })
        .await;
    Ok(response)
}
