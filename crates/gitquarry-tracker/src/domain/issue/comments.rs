//! Comments on an issue: add, list, edit (author-only) and delete
//! (author-only, with a moderator override the caller resolves).

use super::{get_unfiltered, validate_body};
use crate::domain::{DomainError, check_version};
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueComment};
use anyhow::{Context, Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::Viewer;
use gitquarry_wire::{PartialListing, without_contents};
use s3db::Cas;

/// [`add_comment_as`] for a caller below `Developer`, which a locked issue
/// refuses.
pub async fn add_comment(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    author: &str,
    body: &str,
    locale: Locale,
) -> Result<(String, IssueComment, Option<String>)> {
    let commenter = Commenter {
        username: author,
        is_moderator: false,
    };
    add_comment_as(state, target, number, commenter, body, locale).await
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
/// left on an issue that was never created — and [`DomainError::Forbidden`]
/// on a locked issue unless `commenter.is_moderator`.
pub async fn add_comment_as(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    commenter: Commenter<'_>,
    body: &str,
    locale: Locale,
) -> Result<(String, IssueComment, Option<String>)> {
    validate_body(body)?;
    let Some(issue) = get_unfiltered(state, target, number).await? else {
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

/// [`list_comments_unfiltered`] to show them to `viewer`, none if they may not
/// see the issue. Each comes with its version, what
/// [`CommentEdit::expected_version`] is checked against: the storage etag,
/// for the same reason as [`super::get_versioned`]. One that can't be parsed
/// is only counted, see [`issues::list_readable_issue_comments`].
pub async fn list_readable_comments(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
) -> Result<PartialListing<(String, IssueComment, Option<String>)>> {
    if super::is_hidden(state, target, viewer, number).await? {
        return Ok(PartialListing {
            items: Vec::new(),
            unreadable: 0,
        });
    }
    issues::list_readable_issue_comments(&state.backend, &state.cipher, &target.uid, number).await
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

/// `Err` if `comment_id` doesn't exist or `actor` isn't the comment's own
/// author — author-only, no `Developer`+ override.
///
/// # Errors
///
/// [`DomainError::Conflict`] when `edit.expected_version` is set and is not
/// the comment's current version; [`DomainError::Forbidden`] on a locked
/// issue unless `edit.is_moderator`.
pub async fn edit_comment(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    comment_id: &str,
    actor: &str,
    edit: CommentEdit<'_>,
    locale: Locale,
) -> Result<Cas> {
    validate_body(edit.body)?;
    let (comment, etag) =
        issues::get_issue_comment(state.backend.as_ref(), &state.cipher, &target.uid, number, comment_id).await?;
    let Some(mut comment) = comment else {
        bail!(DomainError::NotFound(format!(
            "comment {comment_id} not found on task #{number}"
        )));
    };
    if comment.author != actor {
        bail!(DomainError::Forbidden(i18n::not_comment_author(locale)));
    }
    if !edit.is_moderator
        && get_unfiltered(state, target, number)
            .await?
            .is_some_and(|issue| issue.locked)
    {
        bail!(DomainError::Forbidden(i18n::issue_locked(locale)));
    }
    check_version(edit.expected_version, etag.as_deref(), locale)?;
    comment.body = edit.body.to_string();
    issues::put_issue_comment(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        number,
        comment_id,
        &comment,
        etag.as_deref(),
    )
    .await
}

/// Same author-only bar as [`edit_comment`] — *unless* `is_moderator` (the
/// caller's own permission check, resolved in `webui` before this is ever
/// called). Deliberately delete-only: [`edit_comment`] stays strictly
/// author-only, no override.
pub async fn delete_comment(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    comment_id: &str,
    actor: &str,
    is_moderator: bool,
    locale: Locale,
) -> Result<()> {
    let (comment, _etag) =
        issues::get_issue_comment(state.backend.as_ref(), &state.cipher, &target.uid, number, comment_id).await?;
    let Some(comment) = comment else {
        bail!(DomainError::NotFound(format!(
            "comment {comment_id} not found on task #{number}"
        )));
    };
    if comment.author != actor && !is_moderator {
        bail!(DomainError::Forbidden(i18n::not_comment_author(locale)));
    }
    issues::delete_issue_comment(state.backend.as_ref(), &state.cipher, &target.uid, number, comment_id)
        .await
        .context("couldn't delete the comment, it is still there")
}
