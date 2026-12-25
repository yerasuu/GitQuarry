use super::{IssueNumber, etag};
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::{self, PageRequest};
use crate::api::error::{ApiError, ErrorCode};
use crate::api::merges;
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
        event: IssueEventKindDto,
    },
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

    fn event(event: IssueEventDto) -> Self {
        Entry::Event {
            id: event.id,
            created_at: event.created_at,
            actor: event.actor,
            event: event.kind,
        }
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
fn merge(comments: Vec<IssueCommentDto>, events: Vec<IssueEventDto>) -> Vec<Entry> {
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
            entries.extend(events.next().map(Entry::event));
        }
    }
    entries
}

/// `GET /_api/v1/repos/{uid}/issues/{number}/timeline`: one page of the
/// issue's comments and events, oldest first. A mention from a merge request
/// is left out for a token that can't read the repo's merge requests, which
/// `tracker:*` alone doesn't reach.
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
    // The tracker answers an empty thread for an issue that doesn't exist.
    gate.existing(number).await?;
    let comments = tracker_client::list_issue_comments(gate.link, repo_uid, number)
        .await
        .map_err(|e| tracker_error(&e))?;
    let mut events = tracker_client::list_issue_events(gate.link, repo_uid, number)
        .await
        .map_err(|e| tracker_error(&e))?;
    if !merges::may_read(&principal, repo_uid) {
        events
            .events
            .retain(|event| !matches!(event.kind, IssueEventKindDto::ReferencedByMergeRequest { .. }));
    }
    let partial = events.partial;
    let unreadable = comments.unreadable + events.unreadable;
    let entries = merge(comments.items, events.events);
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
