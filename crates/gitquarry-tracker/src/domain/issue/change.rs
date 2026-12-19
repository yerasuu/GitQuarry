//! One field of an issue changed on its own, which is what a bulk action
//! applies to each selected issue. Unlike [`super::edit`], which replaces
//! every field with the values its form carried, this reads the issue and
//! writes it back under one CAS, so it never overwrites a concurrent edit
//! of the issue's other fields with a stale copy.

use super::{MAX_LABELS, move_milestone_counts, workflow_states};
use crate::domain::DomainError;
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues;
use crate::storage::milestones::{self, MilestoneStatus};
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::time::now_stamp;
use s3db::Cas;

#[derive(Debug, Clone, Copy)]
pub enum IssueChange<'a> {
    /// Must be one of the repo's labels; adding one the issue has is a
    /// no-op.
    AddLabel(&'a str),
    /// Removing one the issue doesn't have is a no-op, so a label since
    /// deleted from the repo can still be taken off.
    RemoveLabel(&'a str),
    /// Replaces every assignee; `None` leaves the issue unassigned.
    SetAssignee(Option<&'a str>),
    /// `None` takes the issue off its milestone. A closed milestone is
    /// refused unless the issue is already on it, as in [`super::edit`].
    SetMilestone(Option<u64>),
}

/// Applies `change` to `number`. Validated before anything is read for the
/// write; nothing is written when the issue already reads as asked.
///
/// # Errors
///
/// [`DomainError::NotFound`] for a missing issue, [`DomainError::Invalid`]
/// for an unknown label, user or milestone, a closed milestone or a full
/// label list, or a failed core or storage call. `Ok(Cas::Conflict)` means
/// the issue changed under the write and nothing was written.
pub async fn change(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    change: IssueChange<'_>,
    locale: Locale,
) -> Result<Cas> {
    let milestone = match change {
        IssueChange::AddLabel(name) => {
            if !state
                .core
                .repo_labels(target.uid.as_str())
                .await?
                .iter()
                .any(|n| n == name)
            {
                bail!(DomainError::Invalid(i18n::unknown_label(locale, name)));
            }
            None
        }
        IssueChange::SetAssignee(Some(username)) => {
            if !state.core.user_exists(username).await? {
                bail!(DomainError::Invalid(i18n::unknown_assignee(locale, username)));
            }
            None
        }
        IssueChange::SetMilestone(Some(wanted)) => {
            let (found, _etag) =
                milestones::get_milestone(state.backend.as_ref(), &state.cipher, &target.uid, wanted).await?;
            let Some(found) = found else {
                bail!(DomainError::Invalid(i18n::milestone_not_found(locale, wanted)));
            };
            Some(found)
        }
        IssueChange::RemoveLabel(_) | IssueChange::SetAssignee(None) | IssueChange::SetMilestone(None) => None,
    };

    let (issue, etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
    let Some(mut issue) = issue else {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    };
    let old_milestone = issue.milestone;
    match change {
        IssueChange::AddLabel(name) => {
            if issue.labels.iter().any(|n| n == name) {
                return Ok(Cas::Ok);
            }
            if issue.labels.len() >= MAX_LABELS {
                bail!(DomainError::Invalid(format!("too many labels (max {MAX_LABELS})")));
            }
            issue.labels.push(name.to_string());
        }
        IssueChange::RemoveLabel(name) => {
            if !issue.labels.iter().any(|n| n == name) {
                return Ok(Cas::Ok);
            }
            issue.labels.retain(|n| n != name);
        }
        IssueChange::SetAssignee(username) => {
            let wanted: Vec<String> = username.map(str::to_string).into_iter().collect();
            if issue.assignees == wanted {
                return Ok(Cas::Ok);
            }
            issue.assignees = wanted;
        }
        IssueChange::SetMilestone(wanted) => {
            if old_milestone == wanted {
                return Ok(Cas::Ok);
            }
            if let Some(found) = &milestone
                && found.status == MilestoneStatus::Closed
            {
                bail!(DomainError::Invalid(i18n::milestone_closed(locale, found.number)));
            }
            issue.milestone = wanted;
        }
    }
    let was_open = match change {
        IssueChange::SetMilestone(_) => Some(issue.is_open(&workflow_states(state, target).await?)),
        _ => None,
    };
    issue.updated_at = now_stamp();
    let cas = issues::put_issue(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &issue,
        etag.as_deref(),
    )
    .await?;
    if cas == Cas::Ok
        && let Some(was_open) = was_open
    {
        move_milestone_counts(state, target, was_open, old_milestone, issue.milestone).await;
    }
    Ok(cas)
}
