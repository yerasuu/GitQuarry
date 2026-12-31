//! Comments on an issue: add, list, edit (author-only) and delete
//! (author-only, with a moderator override the caller resolves).

use super::validate_body;
use crate::domain::{DomainError, check_version};
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, FoundIssues, IssueComment};
use anyhow::{Context, Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::Viewer;
use gitquarry_wire::{PartialListing, without_contents};
use s3db::Cas;

/// The issue a thread belongs to, empty if there is none for `viewer`.
async fn find(state: &TrackerState, target: &TrackerTarget, viewer: &Viewer, number: u64) -> Result<FoundIssues> {
    issues::get_readable_issues(state.backend.as_ref(), &state.cipher, &target.uid, viewer, &[number]).await
}

/// [`add_comment_as`] for a caller below `Developer`, which a locked issue
/// refuses.
pub async fn add_comment(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    author: &str,
    body: &str,
    locale: Locale,
) -> Result<(String, IssueComment, Option<String>)> {
    let commenter = Commenter {
        username: author,
        is_moderator: false,
    };
    add_comment_as(state, target, viewer, number, commenter, body, locale).await
}

/// Who writes a comment, and whether a locked issue still takes it from them.
#[derive(Debug, Clone, Copy)]
pub struct Commenter<'a> {
    pub username: &'a str,
    /// `Developer` or above on the repo, as the caller resolved it.
    pub is_moderator: bool,
}

/// Gives the comment as stored, as [`list_readable_comments`] does. Its version
/// is `None` when it couldn't be read back or was already edited: the comment
/// is there all the same, so that is no error the caller would retry on.
///
/// # Errors
///
/// [`DomainError::NotFound`] if `number` doesn't exist — a comment can't be
/// left on an issue that was never created — or `viewer` may not see it, and
/// [`DomainError::Forbidden`] on a locked issue unless `commenter.is_moderator`.
pub async fn add_comment_as(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    commenter: Commenter<'_>,
    body: &str,
    locale: Locale,
) -> Result<(String, IssueComment, Option<String>)> {
    validate_body(body)?;
    let (issue, _etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, viewer, number).await?;
    let Some(issue) = issue else {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    };
    if issue.locked && !commenter.is_moderator {
        bail!(DomainError::Forbidden(i18n::issue_locked(locale)));
    }
    let comment = IssueComment {
        author: commenter.username.to_string(),
        body: body.to_string(),
        created_at: now_stamp(),
    };
    let backend = state.backend.as_ref();
    let id = issues::add_issue_comment(backend, &state.cipher, &target.uid, number, &comment).await?;
    let version = match issues::get_issue_comment(backend, &state.cipher, &target.uid, number, &id).await {
        Ok((Some(stored), version)) if stored.body == comment.body => version,
        Ok(_) => None,
        Err(e) => {
            tracing::warn!(target: "gitquarry_tracker::domain::issue", repo = %target.uid, issue = number, comment = %id, error = %without_contents(&e), "couldn't read a new comment back for its version");
            None
        }
    };
    Ok((id, comment, version))
}

/// Whoever asks, oldest first, each paired with the storage key
/// `edit_comment`/`delete_comment` need to target it.
pub async fn list_comments_unfiltered(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
) -> Result<Vec<(String, IssueComment)>> {
    issues::list_issue_comments(&state.backend, &state.cipher, &target.uid, number).await
}

/// [`list_comments_unfiltered`] to show them to `viewer`; `None` if the issue
/// doesn't exist or they may not see it. Whoever sees every issue still gets
/// those of one that can't be parsed. Each comes with its version, what
/// [`CommentEdit::expected_version`] is checked against: the storage etag. One
/// that can't be parsed is only counted, see [`issues::list_readable_issue_comments`].
pub async fn list_readable_comments(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
) -> Result<Option<PartialListing<(String, IssueComment, Option<String>)>>> {
    if find(state, target, viewer, number).await?.is_empty() {
        return Ok(None);
    }
    issues::list_readable_issue_comments(&state.backend, &state.cipher, &target.uid, number)
        .await
        .map(Some)
}

/// One comment of one issue.
#[derive(Debug, Clone, Copy)]
pub struct CommentRef<'a> {
    pub issue: u64,
    /// The storage key a listing pairs the comment with.
    pub id: &'a str,
}

/// What [`edit_comment`] writes over a comment.
#[derive(Debug, Clone, Copy)]
pub struct CommentEdit<'a> {
    pub body: &'a str,
    /// The version the edit was made against; `None` skips the check.
    pub expected_version: Option<&'a str>,
    /// `Developer` or above on the repo, as the caller resolved it: on a
    /// locked issue only such an author may still edit their comment. It
    /// never lets anyone edit someone else's.
    pub is_moderator: bool,
}

/// `Err` if `at` doesn't exist or `actor` isn't the comment's own
/// author — author-only, no `Developer`+ override.
///
/// # Errors
///
/// [`DomainError::NotFound`] if the issue doesn't exist or `viewer` may not see
/// it, told before anything about the comment; [`DomainError::Conflict`] when
/// `edit.expected_version` is set and is not the comment's current version;
/// [`DomainError::Forbidden`] on a locked issue unless `edit.is_moderator`.
pub async fn edit_comment(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    at: CommentRef<'_>,
    actor: &str,
    edit: CommentEdit<'_>,
    locale: Locale,
) -> Result<Cas> {
    validate_body(edit.body)?;
    let CommentRef { issue: number, id } = at;
    let found = find(state, target, viewer, number).await?;
    if found.is_empty() {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    }
    let (comment, etag) =
        issues::get_issue_comment(state.backend.as_ref(), &state.cipher, &target.uid, number, id).await?;
    let Some(mut comment) = comment else {
        bail!(DomainError::NotFound(format!(
            "comment {id} not found on task #{number}"
        )));
    };
    if comment.author != actor {
        bail!(DomainError::Forbidden(i18n::not_comment_author(locale)));
    }
    // Whether a damaged one is locked can't be told.
    if !edit.is_moderator && found.issues.first().is_none_or(|issue| issue.locked) {
        bail!(DomainError::Forbidden(i18n::issue_locked(locale)));
    }
    check_version(edit.expected_version, etag.as_deref(), locale)?;
    comment.body = edit.body.to_string();
    issues::put_issue_comment(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        number,
        id,
        &comment,
        etag.as_deref(),
    )
    .await
}

/// Same author-only bar as [`edit_comment`] — *unless* `is_moderator` (the
/// caller's own permission check, resolved in `webui` before this is ever
/// called) — and the same answer for an issue that `viewer` may not see.
/// Deliberately delete-only: [`edit_comment`] stays strictly
/// author-only, no override.
pub async fn delete_comment(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    at: CommentRef<'_>,
    actor: &str,
    is_moderator: bool,
    locale: Locale,
) -> Result<()> {
    let CommentRef { issue: number, id } = at;
    if find(state, target, viewer, number).await?.is_empty() {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    }
    let (comment, _etag) =
        issues::get_issue_comment(state.backend.as_ref(), &state.cipher, &target.uid, number, id).await?;
    let Some(comment) = comment else {
        bail!(DomainError::NotFound(format!(
            "comment {id} not found on task #{number}"
        )));
    };
    if comment.author != actor && !is_moderator {
        bail!(DomainError::Forbidden(i18n::not_comment_author(locale)));
    }
    issues::delete_issue_comment(state.backend.as_ref(), &state.cipher, &target.uid, number, id)
        .await
        .context("couldn't delete the comment, it is still there")
}
