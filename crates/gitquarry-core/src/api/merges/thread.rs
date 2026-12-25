//! A merge request's comments and reviews: their paged lists, and how much of
//! them its view holds.

use super::read::{CommentBody, ReviewBody};
use super::{Access, Gate, MrNumber, no_such_mr};
use crate::api::auth::ApiPrincipal;
use crate::api::cursor::{self, Page, PageRequest, PartialPage};
use crate::api::error::ApiError;
use crate::api::repos::RepoUid;
use crate::app::AppContext;
use crate::domain::merge_request as mrs;
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::sync::Arc;

/// Bytes left in an answer for the thread entries it lists.
pub(super) struct Room(usize);

/// Kept free of entries for what surrounds them: the resource envelope, or a
/// page's cursor and count.
const ENVELOPE_BYTES: usize = 1024;

impl Room {
    /// What the response cap leaves beside `others`, the rest of the answer.
    pub(super) fn beside<T: Serialize>(ctx: &AppContext, others: &T) -> Result<Room, ApiError> {
        let taken = json_len(others)? + ENVELOPE_BYTES;
        Ok(Room(ctx.api_limits.max_response_bytes().saturating_sub(taken)))
    }

    /// Whether `entry` still fits, taking its room if it does.
    fn take<T: Serialize>(&mut self, entry: &T) -> Result<bool, ApiError> {
        let left = self.0.checked_sub(json_len(entry)? + 1);
        self.0 = left.unwrap_or(self.0);
        Ok(left.is_some())
    }

    /// As many of the first `entries` as fit, stopping at the first that
    /// doesn't, so what is left out is always the newest.
    fn fill<T: Serialize>(&mut self, mut entries: Vec<T>) -> Result<Vec<T>, ApiError> {
        let mut kept = 0;
        while let Some(entry) = entries.get(kept)
            && self.take(entry)?
        {
            kept += 1;
        }
        entries.truncate(kept);
        Ok(entries)
    }

    /// Fills both threads of a view. Comments are sure of half the room, so
    /// long reviews can't push them all out, and either gets what the other
    /// leaves.
    pub(super) fn share(
        mut self,
        reviews: Vec<ReviewBody>,
        comments: Vec<CommentBody>,
    ) -> Result<(Vec<ReviewBody>, Vec<CommentBody>), ApiError> {
        let half = self.0 / 2;
        let mut reserved = 0;
        for comment in &comments {
            if reserved >= half {
                break;
            }
            reserved += json_len(comment)? + 1;
        }
        let reserved = reserved.min(half);
        self.0 -= reserved;
        let reviews = self.fill(reviews)?;
        self.0 += reserved;
        Ok((reviews, self.fill(comments)?))
    }
}

fn json_len<T: Serialize>(value: &T) -> Result<usize, ApiError> {
    serde_json::to_vec(value)
        .map(|json| json.len())
        .map_err(|e| ApiError::internal(&anyhow::Error::new(e)))
}

/// The entries of a thread that [`page_of`] needs for one page: those after the
/// cursor's key, and one more than `limit`, which tells that there is a next
/// page. The thread is read to its end all the same, since every page counts
/// what is damaged in all of it.
struct Window<T> {
    /// The last entry's key: they sort by the time they were made, and one
    /// deleted between two pages moves no other.
    after: Option<String>,
    limit: usize,
    entries: Vec<(String, T)>,
}

impl<T> Window<T> {
    fn new(ctx: &AppContext, page: &PageRequest, scope: &str) -> Result<Self, ApiError> {
        Ok(Window {
            after: page.position(&ctx.cipher, scope)?,
            limit: page.limit(),
            entries: Vec::new(),
        })
    }

    fn offer(&mut self, key: String, entry: T) {
        if self.entries.len() <= self.limit && self.after.as_ref().is_none_or(|after| key > *after) {
            self.entries.push((key, entry));
        }
    }
}

/// The start of a thread that is enough to fill a view, and how long the
/// thread is. What is over is told from the text alone, which takes no less
/// room in the answer than here.
pub(super) struct Head<T> {
    pub(super) entries: Vec<(String, T)>,
    pub(super) total: usize,
    room: usize,
}

impl<T> Head<T> {
    pub(super) fn new(ctx: &AppContext) -> Self {
        Head {
            entries: Vec::new(),
            total: 0,
            room: ctx.api_limits.max_response_bytes(),
        }
    }

    /// `text` is the length of what `entry` says, its key aside. The one that
    /// goes over the room is kept, for [`Room`] to stop at.
    pub(super) fn offer(&mut self, key: String, entry: T, text: usize) {
        self.total += 1;
        if self.room > 0 {
            self.room = self.room.saturating_sub(key.len() + text);
            self.entries.push((key, entry));
        }
    }
}

/// One page of `entries`, keyed, oldest first and what a [`Window`] kept. A
/// page ends before `limit` rather than go over the response cap.
fn page_of<T: Serialize>(
    ctx: &AppContext,
    page: &PageRequest,
    scope: &str,
    entries: impl Iterator<Item = (String, T)>,
    unreadable: usize,
) -> Result<Response, ApiError> {
    let mut entries = entries.peekable();
    let mut room = Room::beside(ctx, &())?;
    let mut items = Vec::with_capacity(page.limit());
    let mut last = None;
    while items.len() < page.limit()
        && let Some((_, entry)) = entries.peek()
    {
        if !room.take(entry)? {
            // The first one goes in regardless, or its page would never advance.
            if !items.is_empty() {
                break;
            }
            room.0 = 0;
        }
        if let Some((key, entry)) = entries.next() {
            last = Some(key);
            items.push(entry);
        }
    }
    let next_cursor = match (entries.peek(), last) {
        (Some(_), Some(last)) => Some(cursor::seal(&ctx.cipher, scope, &last)?),
        _ => None,
    };
    Ok(Json(PartialPage {
        page: Page { items, next_cursor },
        unreadable,
    })
    .into_response())
}

/// `GET /_api/v1/repos/{uid}/merges/{number}/comments`: one page of the merge
/// request's comments, oldest first.
pub(in crate::api) async fn comments(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: MrNumber,
    page: PageRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Access::Read).await?;
    let target = &gate.target.resolved;
    let number = number.get()?;
    let scope = format!("merges.comments:{}:{}:{number}", principal.token().uid, target.uid);
    let internal = |e: anyhow::Error| ApiError::internal(&e);
    mrs::get(&ctx, target, number)
        .await
        .map_err(internal)?
        .ok_or_else(no_such_mr)?;
    let mut window = Window::new(&ctx, &page, &scope)?;
    let unreadable = mrs::visit_readable_comments(&ctx, target, number, |key, comment| window.offer(key, comment))
        .await
        .map_err(internal)?;
    let entries = window
        .entries
        .into_iter()
        .map(|(key, comment)| (key.clone(), CommentBody::from((key, comment))));
    page_of(&ctx, &page, &scope, entries, unreadable)
}

/// `GET /_api/v1/repos/{uid}/merges/{number}/reviews`: one page of the merge
/// request's reviews, oldest first, each as the view shows it.
pub(in crate::api) async fn reviews(
    State(ctx): State<Arc<AppContext>>,
    principal: ApiPrincipal,
    uid: RepoUid,
    number: MrNumber,
    page: PageRequest,
) -> Result<Response, ApiError> {
    let gate = Gate::open(&ctx, &principal, uid, Access::Read).await?;
    let target = &gate.target.resolved;
    let number = number.get()?;
    let scope = format!("merges.reviews:{}:{}:{number}", principal.token().uid, target.uid);
    let internal = |e: anyhow::Error| ApiError::internal(&e);
    let mr = mrs::get(&ctx, target, number)
        .await
        .map_err(internal)?
        .ok_or_else(no_such_mr)?;
    let head_sha = mrs::source_head(&ctx, target, &mr).await.map_err(internal)?;
    let mut window = Window::new(&ctx, &page, &scope)?;
    let unreadable = mrs::visit_readable_reviews(&ctx, target, number, |key, review| window.offer(key, review))
        .await
        .map_err(internal)?;
    let entries = window
        .entries
        .into_iter()
        .map(|(key, review)| (key, ReviewBody::new(review, head_sha.as_deref())));
    page_of(&ctx, &page, &scope, entries, unreadable)
}
