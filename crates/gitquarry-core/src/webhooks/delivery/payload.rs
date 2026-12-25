//! The JSON body of a delivery, schema 1. Every key is always present except
//! `head_sha` and `merge_commit_sha`, which are left out when unknown (never
//! sent as `null`), so a receiver ignoring unknown keys keeps working:
//!
//! ```json
//! {
//!   "schema": 1,
//!   "event": "push" | "issue" | "merge_request" | "merge_request_updated" | "merge_request_comment"
//!            | "merge_request_review",
//!   "action": null | "opened" | "closed" | "reopened" | "updated" | "merged" | "created"
//!             | "approved" | "changes_requested" | "commented",
//!   "repository": { "uid": "<32 hex>", "path": "<owner>/<name>" },
//!   "sender": null | { "name": "<username>" },
//!   "number": null | 42,
//!   "head_sha": "<sha>",            // optional
//!   "merge_commit_sha": "<sha>",    // optional
//!   "refs": [ { "ref": "refs/heads/main", "before": null | "<sha>", "after": null | "<sha>" } ],
//!   "refs_truncated": false
//! }
//! ```
//!
//! `action` and `number` are `null` for a push, `refs` is empty for anything
//! else; `before`/`after` are `null` for a ref created/deleted by the push.
//! A merge in GitQuarry is delivered as a `push` of its target branch too,
//! `sender` the merger. `sender` is the pusher when known; for a merge
//! request, the user who acted: its author on `opened`, whoever merged,
//! closed, reopened or edited it (the token's owner through the API), or
//! the pusher (or merger) on a `merge_request_updated`. It is the author of a
//! comment or review, and `null` for issue events and for a merge request
//! closed or merged upstream by an external mirror. A comment's `action` is
//! `created`; a review's is its verdict.
//!
//! On a `merge_request` or `merge_request_updated` event, `head_sha` is the
//! source branch's head when the event was raised (absent if the branch or
//! its fork is gone) and `merge_commit_sha` is the commit a `merged` landed
//! as; both are absent on every other event, and `merge_commit_sha` on every
//! other action. A `merge_request` `updated` is an edit of its metadata.
//! Commits reaching the source branch of an open merge request (a push, an
//! API commit, or a merge in GitQuarry whose target is that branch) raise
//! one `merge_request_updated` event, action `updated`, per merge request,
//! on the repo that holds it, with the new head; it goes only to webhooks
//! subscribed to `merge_request_updated`, so a webhook subscribed to both
//! types gets each change once.
//! New `event` and `action` values are additive and keep schema 1: a receiver
//! only gets the events its webhook subscribes to. Nothing else goes in
//! (no titles, bodies, labels or tokens): a receiver that wants more fetches
//! it with its own credentials. A push whose ref list would take the body
//! past [`MAX_PAYLOAD_BYTES`] keeps the refs that fit, in ref-name order,
//! and sets `refs_truncated`. A change to this shape that a receiver could
//! trip on bumps [`PAYLOAD_SCHEMA`].

use crate::events::{IssueAction, MergeRequestAction, RefUpdate, RepoEvent};
use crate::storage::merge_requests::ReviewVerdict;
use crate::storage::uid::Uid;
use crate::webhooks::WebhookEvent;
use serde::Serialize;

/// The `schema` every body carries.
pub const PAYLOAD_SCHEMA: u32 = 1;

/// Largest body ever sent, in bytes (v1 fixed value).
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;

#[derive(Serialize)]
struct Body<'a> {
    schema: u32,
    event: WebhookEvent,
    action: Option<&'static str>,
    repository: Repository<'a>,
    sender: Option<Sender<'a>>,
    number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    head_sha: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    merge_commit_sha: Option<&'a str>,
    refs: &'a [Ref<'a>],
    refs_truncated: bool,
}

#[derive(Serialize)]
struct Repository<'a> {
    uid: &'a str,
    path: &'a str,
}

#[derive(Serialize)]
struct Sender<'a> {
    name: &'a str,
}

#[derive(Serialize)]
struct Ref<'a> {
    #[serde(rename = "ref")]
    refname: &'a str,
    before: Option<&'a str>,
    after: Option<&'a str>,
}

/// The webhook event a bus event is delivered as; `None` for events no
/// webhook subscribes to.
pub(crate) fn kind(event: &RepoEvent) -> Option<(WebhookEvent, &Uid)> {
    match event {
        RepoEvent::Push { repo_uid, .. } => Some((WebhookEvent::Push, repo_uid)),
        RepoEvent::Issue { repo_uid, .. } => Some((WebhookEvent::Issue, repo_uid)),
        RepoEvent::MergeRequest {
            repo_uid,
            action: MergeRequestAction::SourceMoved,
            ..
        } => Some((WebhookEvent::MergeRequestUpdated, repo_uid)),
        RepoEvent::MergeRequest { repo_uid, .. } => Some((WebhookEvent::MergeRequest, repo_uid)),
        RepoEvent::MergeRequestComment { repo_uid, .. } => Some((WebhookEvent::MergeRequestComment, repo_uid)),
        RepoEvent::MergeRequestReview { repo_uid, .. } => Some((WebhookEvent::MergeRequestReview, repo_uid)),
        RepoEvent::Release { .. } | RepoEvent::PacksPulled { .. } => None,
    }
}

/// The body for `event` in the repo now at `repo_path`. `None` for an event
/// [`kind`] doesn't deliver, or one whose body can't fit
/// [`MAX_PAYLOAD_BYTES`] even without refs.
pub(crate) fn render(event: &RepoEvent, repo_path: &str) -> Option<String> {
    let (kind, repo_uid) = kind(event)?;
    let mut body = Body {
        schema: PAYLOAD_SCHEMA,
        event: kind,
        action: None,
        repository: Repository {
            uid: repo_uid.as_str(),
            path: repo_path,
        },
        sender: None,
        number: None,
        head_sha: None,
        merge_commit_sha: None,
        refs: &[],
        refs_truncated: false,
    };
    let refs: Vec<Ref>;
    match event {
        RepoEvent::Push {
            refs: updates, pusher, ..
        } => {
            body.sender = pusher.as_deref().map(|name| Sender { name });
            let empty = serde_json::to_string(&body).ok()?.len();
            let (fitting, truncated) = fit_refs(updates, MAX_PAYLOAD_BYTES.saturating_sub(empty));
            refs = fitting;
            body.refs = &refs;
            body.refs_truncated = truncated;
        }
        RepoEvent::Issue { number, action, .. } => {
            body.number = Some(*number);
            body.action = Some(match action {
                IssueAction::Opened => "opened",
                IssueAction::Closed => "closed",
                IssueAction::Reopened => "reopened",
            });
        }
        RepoEvent::MergeRequest {
            number,
            action,
            actor,
            head_sha,
            merge_commit_sha,
            ..
        } => {
            body.number = Some(*number);
            body.sender = actor.as_deref().map(|name| Sender { name });
            body.head_sha = head_sha.as_deref();
            body.merge_commit_sha = merge_commit_sha.as_deref();
            body.action = Some(match action {
                MergeRequestAction::Opened => "opened",
                MergeRequestAction::Updated | MergeRequestAction::SourceMoved => "updated",
                MergeRequestAction::Merged => "merged",
                MergeRequestAction::Closed => "closed",
                MergeRequestAction::Reopened => "reopened",
            });
        }
        RepoEvent::MergeRequestComment { number, author, .. } => {
            body.number = Some(*number);
            body.action = Some("created");
            body.sender = Some(Sender { name: author });
        }
        RepoEvent::MergeRequestReview {
            number,
            author,
            verdict,
            ..
        } => {
            body.number = Some(*number);
            body.action = Some(match verdict {
                ReviewVerdict::Approved => "approved",
                ReviewVerdict::ChangesRequested => "changes_requested",
                ReviewVerdict::Commented => "commented",
            });
            body.sender = Some(Sender { name: author });
        }
        RepoEvent::Release { .. } | RepoEvent::PacksPulled { .. } => return None,
    }
    let json = serde_json::to_string(&body).ok()?;
    (json.len() <= MAX_PAYLOAD_BYTES).then_some(json)
}

/// The leading refs whose JSON fits in `room` bytes (each costs its own
/// length plus a separating comma), and whether any were left out.
fn fit_refs(updates: &[RefUpdate], room: usize) -> (Vec<Ref<'_>>, bool) {
    let mut used = 0;
    let mut refs = Vec::with_capacity(updates.len());
    for update in updates {
        let entry = Ref {
            refname: &update.refname,
            before: update.old.as_deref(),
            after: update.new.as_deref(),
        };
        let cost = serde_json::to_string(&entry).map_or(usize::MAX, |json| json.len() + 1);
        if used + cost > room {
            return (refs, true);
        }
        used += cost;
        refs.push(entry);
    }
    (refs, false)
}
