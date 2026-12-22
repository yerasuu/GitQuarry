//! Comments on an issue: add, list, edit (author-only) and delete
//! (author-only, with a moderator override the caller resolves).

use super::{get, validate_body};
use crate::domain::{DomainError, check_version};
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueComment};
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::time::now_stamp;
use s3db::Cas;

/// `Err` if `number` doesn't exist — a comment can't be left on an issue
/// that was never created.
pub async fn add_comment(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    author: &str,
    body: &str,
    locale: Locale,
) -> Result<()> {
    validate_body(body)?;
    if get(state, target, number).await?.is_none() {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    }
    let comment = IssueComment {
        author: author.to_string(),
        body: body.to_string(),
        created_at: now_stamp(),
    };
    issues::add_issue_comment(state.backend.as_ref(), &state.cipher, &target.uid, number, &comment).await
}

/// Oldest first, each paired with the storage key `edit_comment`/
/// `delete_comment` need to target it.
pub async fn list_comments(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
) -> Result<Vec<(String, IssueComment)>> {
    issues::list_issue_comments(&state.backend, &state.cipher, &target.uid, number).await
}

/// [`list_comments`] with each comment's version, what
/// [`CommentEdit::expected_version`] is checked against: the storage etag,
/// for the same reason as [`super::get_versioned`].
pub async fn list_comments_versioned(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
) -> Result<Vec<(String, IssueComment, Option<String>)>> {
    issues::list_issue_comments_versioned(&state.backend, &state.cipher, &target.uid, number).await
}

/// What [`edit_comment`] writes over a comment.
#[derive(Debug, Clone, Copy)]
pub struct CommentEdit<'a> {
    pub body: &'a str,
    /// The version the edit was made against; `None` skips the check.
    pub expected_version: Option<&'a str>,
}

/// `Err` if `comment_id` doesn't exist or `actor` isn't the comment's own
/// author — author-only, no `Developer`+ override.
///
/// # Errors
///
/// [`DomainError::Conflict`] when `edit.expected_version` is set and is not
/// the comment's current version.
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
            "comment {comment_id} not found on issue #{number}"
        )));
    };
    if comment.author != actor {
        bail!(DomainError::Forbidden(i18n::not_comment_author(locale)));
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
            "comment {comment_id} not found on issue #{number}"
        )));
    };
    if comment.author != actor && !is_moderator {
        bail!(DomainError::Forbidden(i18n::not_comment_author(locale)));
    }
    issues::delete_issue_comment(state.backend.as_ref(), &state.cipher, &target.uid, number, comment_id).await;
    Ok(())
}
