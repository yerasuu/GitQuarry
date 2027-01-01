use super::{IssueNumber, etag, no_such_issue};
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::{self, PageRequest};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::repos::RepoUid;
use crate::api::resource::Operation;
use crate::api::tracker::{Gate, tracker_error};
use crate::app::AppContext;
use crate::tracker_client;
use axum::Json;
use axum::extract::State;
use gitquarry_wire::tracker::{IssueCommentDto, IssueEventDto, IssueEventKindDto};
use serde::Serialize;
use std::sync::Arc;

/// One line of the timeline. An event keeps the `type` and fields of its
/// kind at the top level; a kind this server can't name is `unknown`.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Entry {
    Comment {
        id: String,
        created_at: String,
        actor: String,
        body: String,
        etag: Option<String>,
    },
    Event {
        id: String,
        created_at: String,
        /// `null` on an event recorded before every route carried an actor.
        actor: Option<String>,
        #[serde(flatten)]
        event: EventKind,
    },
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum EventKind {
    Whole(IssueEventKindDto),
    Numberless(NumberlessKind),
}

/// The kinds that keep their place on the timeline of a token that can't
/// read merge requests, named as in [`IssueEventKindDto`].
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum NumberlessKind {
    ClosedByMergeRequest,
}

impl EventKind {
    /// `kind` without the number of any merge request, `None` for one that
    /// says nothing else.
    fn without_merge_request(kind: IssueEventKindDto) -> Option<Self> {
        match kind {
            IssueEventKindDto::ReferencedByMergeRequest { .. }
            | IssueEventKindDto::MergeRequestLinked { .. }
            | IssueEventKindDto::MergeRequestUnlinked { .. } => None,
            IssueEventKindDto::ClosedByMergeRequest { .. } => {
                Some(EventKind::Numberless(NumberlessKind::ClosedByMergeRequest))
            }
            kind => Some(EventKind::Whole(kind)),
        }
    }
}

impl Entry {
    fn comment(comment: IssueCommentDto) -> Self {
        Entry::Comment {
            id: comment.id,
            created_at: comment.created_at,
            actor: comment.author,
            body: comment.body,
            etag: comment.version.as_deref().map(etag),
        }
    }

    /// `None` for an event the token is not told of.
    fn event(event: IssueEventDto, reads_merge_requests: bool) -> Option<Self> {
        let kind = if reads_merge_requests {
            EventKind::Whole(event.kind)
        } else {
            EventKind::without_merge_request(event.kind)?
        };
        Some(Entry::Event {
            id: event.id,
            created_at: event.created_at,
            actor: event.actor,
            event: kind,
        })
    }
}

/// `items` and `next_cursor` as every listing, plus whether the tracker
/// left older events out and how many damaged comments and events are missing.
#[derive(Debug, Serialize)]
pub(in crate::api) struct TimelinePage {
    items: Vec<Entry>,
    next_cursor: Option<String>,
    partial: bool,
    unreadable: usize,
}

/// Both threads are sorted by their thread id, which is chronological and
/// drawn from one clock format, so a plain merge keeps the order; a comment
/// goes before an event of the same id, as the web timeline does.
fn merge(comments: Vec<IssueCommentDto>, events: Vec<IssueEventDto>, reads_merge_requests: bool) -> Vec<Entry> {
    let mut entries = Vec::with_capacity(comments.len() + events.len());
    let mut comments = comments.into_iter().peekable();
    let mut events = events.into_iter().peekable();
    loop {
        let take_comment = match (comments.peek(), events.peek()) {
            (Some(comment), Some(event)) => comment.id <= event.id,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        if take_comment {
            entries.extend(comments.next().map(Entry::comment));
        } else {
            entries.extend(
                events
                    .next()
                    .and_then(|event| Entry::event(event, reads_merge_requests)),
            );
        }
    }
    entries
}

/// `GET /_api/v1/repos/{uid}/issues/{number}/timeline`: one page of the
/// issue's comments and events, oldest first. A mention from a merge request
/// or a link to one is left out for a token that can't read the repo's merge
/// requests, and a close by one comes without its number. A change of the time
/// estimate is told to whom the time logged is, see [`Gate::time_reader`].
pub(in crate::api) async fn timeline(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: IssueNumber,
    page: PageRequest,
) -> Result<Json<TimelinePage>, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Operation::Read).await?;
    let number = number.get()?;
    let repo_uid = &gate.target.resolved.uid;
    let scope = format!("issues.timeline:{}:{repo_uid}:{number}", principal.token().uid);
    let skip = page
        .position(&ctx.cipher, &scope)?
        .map(|p| {
            p.parse::<usize>().map_err(|_| {
                ApiError::new(ErrorCode::InvalidCursor, "the cursor is not valid for this listing")
                    .with_hint("pass back `next_cursor` from the previous page unchanged")
            })
        })
        .transpose()?
        .unwrap_or(0);
    let comments = tracker_client::list_issue_comments(gate.link, repo_uid, &gate.viewer, number)
        .await
        .map_err(|e| tracker_error(&e))?
        .ok_or_else(no_such_issue)?;
    let reader = gate.time_reader(&ctx, &principal).await?;
    let events = tracker_client::list_issue_events(gate.link, repo_uid, &gate.viewer, number, &reader)
        .await
        .map_err(|e| tracker_error(&e))?
        .ok_or_else(no_such_issue)?;
    let partial = events.partial;
    let unreadable = comments.unreadable + events.unreadable;
    let entries = merge(comments.items, events.events, gate.reads_merge_requests);
    let total = entries.len();
    let end = skip.saturating_add(page.limit()).min(total);
    let items: Vec<Entry> = entries.into_iter().skip(skip).take(page.limit()).collect();
    let next_cursor = (end < total)
        .then(|| cursor::seal(&ctx.cipher, &scope, &end.to_string()))
        .transpose()?;
    Ok(Json(TimelinePage {
        items,
        next_cursor,
        partial,
        unreadable,
    }))
}
