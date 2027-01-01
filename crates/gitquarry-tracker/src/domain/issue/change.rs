//! One field of an issue changed on its own, which is what a bulk action
//! applies to each selected issue and what the issue page's sidebar
//! pickers apply. Unlike [`super::edit`], which replaces
//! every field with the values its form carried, this reads the issue and
//! writes it back under one CAS, so it never overwrites a concurrent edit
//! of the issue's other fields with a stale copy.

use super::relations::{check_reparent, parent_change};
use super::write::{Edit, write};
use super::{IssueFields, validate_fields};
use crate::domain::DomainError;
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues;
use crate::storage::milestones::{self, MilestoneStatus};
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::tracker::{
    MAX_ISSUE_ASSIGNEES, MAX_ISSUE_ESTIMATE, MAX_ISSUE_LABELS, MAX_ISSUE_TIME_ESTIMATE, Viewer,
};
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
    /// Replaces every label with these, each one of the repo's labels or one
    /// the issue already holds (so a label since deleted from the repo
    /// survives the picker that doesn't offer it).
    SetLabels(&'a [String]),
    /// Replaces every assignee; each must be a real user.
    SetAssignees(&'a [String]),
    /// `None` clears it; an id outside the repo's priorities is refused
    /// unless the issue already holds it.
    SetPriority(Option<&'a str>),
    /// As [`Self::SetPriority`], for the repo's kinds. A new one that doesn't
    /// fit between the issue's parent and children is refused as well.
    SetKind(Option<&'a str>),
    /// `None` clears it.
    SetEstimate(Option<u32>),
    /// Minutes, from 1 to [`MAX_ISSUE_TIME_ESTIMATE`]; `None` clears it.
    SetTimeEstimate(Option<u32>),
    /// `None` leaves the issue without a parent. A new one is held to the
    /// same rules as in [`super::edit_relations`], and one that the viewer may
    /// not see is kept rather than cleared.
    SetParent(Option<u64>),
    /// Marks the issue as confidential or takes the mark off, which only a
    /// viewer who sees every confidential issue may do.
    SetConfidential {
        confidential: bool,
        /// The version [`super::get_versioned`] gave of what the actor agreed to
        /// publish. Only for taking the mark off, which is refused without it.
        confirmed: Option<&'a str>,
    },
}

/// Applies `change` to `number`. Nothing is written when the change is refused
/// or the issue already reads as asked. Only assignees the issue doesn't hold
/// yet need a grant on `target`, so a revoked grant doesn't block changing the
/// others.
///
/// # Errors
///
/// [`DomainError::NotFound`] for an issue that is missing or that
/// `viewer` may not see, [`DomainError::Invalid`]
/// for an unknown label, user or milestone, a closed milestone, a full label
/// list or a kind or parent that doesn't fit the hierarchy,
/// [`DomainError::Forbidden`] for a viewer who doesn't see every confidential
/// issue and would mark this one, take its mark off or change who is assigned to
/// it while it is marked, [`DomainError::Conflict`] if what was confirmed isn't
/// what would be published, [`DomainError::ReaderFloor`] for a mark or a time estimate
/// that the bucket isn't ready for, or a failed core or storage call. `Ok(Cas::Conflict)` means the issue changed
/// under the write and nothing was written.
pub async fn change(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    actor: &str,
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
        IssueChange::SetMilestone(Some(wanted)) => {
            let (found, _etag) =
                milestones::get_milestone(state.backend.as_ref(), &state.cipher, &target.uid, wanted).await?;
            let Some(found) = found else {
                bail!(DomainError::Invalid(i18n::milestone_not_found(locale, wanted)));
            };
            Some(found)
        }
        IssueChange::SetAssignees(usernames) => {
            if usernames.len() > MAX_ISSUE_ASSIGNEES {
                bail!(DomainError::Invalid(format!(
                    "too many assignees (max {MAX_ISSUE_ASSIGNEES})"
                )));
            }
            None
        }
        IssueChange::SetEstimate(Some(points)) if points > MAX_ISSUE_ESTIMATE => {
            bail!(DomainError::Invalid(i18n::estimate_out_of_range(
                locale,
                MAX_ISSUE_ESTIMATE
            )));
        }
        IssueChange::SetTimeEstimate(Some(minutes)) => {
            check_time_estimate(minutes, locale)?;
            None
        }
        IssueChange::RemoveLabel(_)
        | IssueChange::SetAssignee(_)
        | IssueChange::SetMilestone(None)
        | IssueChange::SetLabels(_)
        | IssueChange::SetPriority(_)
        | IssueChange::SetKind(_)
        | IssueChange::SetEstimate(_)
        | IssueChange::SetTimeEstimate(None)
        | IssueChange::SetParent(_)
        | IssueChange::SetConfidential { .. } => None,
    };

    let (issue, etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, viewer, number).await?;
    let Some(mut issue) = issue else {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    };
    let old_milestone = issue.milestone;
    let before = issue.clone();
    match change {
        IssueChange::AddLabel(name) => {
            if issue.labels.iter().any(|n| n == name) {
                return Ok(Cas::Ok);
            }
            if issue.labels.len() >= MAX_ISSUE_LABELS {
                bail!(DomainError::Invalid(format!(
                    "too many labels (max {MAX_ISSUE_LABELS})"
                )));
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
            if let Some(username) = username {
                require_assignable(state, target, &issue.assignees, username, locale).await?;
            }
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
        IssueChange::SetLabels(names) => {
            if names.len() > MAX_ISSUE_LABELS {
                bail!(DomainError::Invalid(format!(
                    "too many labels (max {MAX_ISSUE_LABELS})"
                )));
            }
            if names.iter().any(|name| !issue.labels.contains(name)) {
                let known = state.core.repo_labels(target.uid.as_str()).await?;
                if let Some(name) = names
                    .iter()
                    .find(|name| !issue.labels.contains(name) && !known.contains(name))
                {
                    bail!(DomainError::Invalid(i18n::unknown_label(locale, name)));
                }
            }
            let mut wanted: Vec<String> = Vec::with_capacity(names.len());
            for name in names {
                if !wanted.contains(name) {
                    wanted.push(name.clone());
                }
            }
            if issue.labels == wanted {
                return Ok(Cas::Ok);
            }
            issue.labels = wanted;
        }
        IssueChange::SetAssignees(usernames) => {
            if issue.assignees == usernames {
                return Ok(Cas::Ok);
            }
            for username in usernames {
                require_assignable(state, target, &issue.assignees, username, locale).await?;
            }
            issue.assignees = usernames.to_vec();
        }
        IssueChange::SetPriority(wanted) => {
            if issue.priority.as_deref() == wanted {
                return Ok(Cas::Ok);
            }
            let fields = IssueFields {
                priority: wanted,
                kind: None,
            };
            validate_fields(state, target, viewer, fields, Some((&issue, issue.parent)), locale).await?;
            issue.priority = wanted.map(str::to_string);
        }
        IssueChange::SetKind(wanted) => {
            if issue.kind.as_deref() == wanted {
                return Ok(Cas::Ok);
            }
            let fields = IssueFields {
                priority: None,
                kind: wanted,
            };
            validate_fields(state, target, viewer, fields, Some((&issue, issue.parent)), locale).await?;
            issue.kind = wanted.map(str::to_string);
        }
        IssueChange::SetEstimate(points) => {
            if issue.estimate == points {
                return Ok(Cas::Ok);
            }
            issue.estimate = points;
        }
        IssueChange::SetTimeEstimate(minutes) => {
            if issue.time_estimate == minutes {
                return Ok(Cas::Ok);
            }
            issue.time_estimate = minutes;
        }
        IssueChange::SetParent(wanted) => {
            let Some(change) = parent_change(state, target, viewer, &issue, wanted).await? else {
                return Ok(Cas::Ok);
            };
            if let Some(parent) = change.parent() {
                check_reparent(state, target, viewer, &issue, parent, locale).await?;
            }
            issue.parent = change.parent();
        }
        IssueChange::SetConfidential { confidential, .. } => {
            if issue.confidential == confidential {
                return Ok(Cas::Ok);
            }
            issue.confidential = confidential;
        }
    }
    let confirmed = match change {
        IssueChange::SetConfidential { confirmed, .. } => confirmed,
        _ => None,
    };
    let edit = Edit {
        viewer,
        actor,
        before: &before,
        etag: etag.as_deref(),
        confirmed,
    };
    write(state, target, edit, issue, locale).await
}

/// # Errors
///
/// [`DomainError::Invalid`] for minutes out of bounds.
pub(super) fn check_time_estimate(minutes: u32, locale: Locale) -> Result<()> {
    if !(1..=MAX_ISSUE_TIME_ESTIMATE).contains(&minutes) {
        bail!(DomainError::Invalid(i18n::time_estimate_out_of_range(
            locale,
            MAX_ISSUE_TIME_ESTIMATE
        )));
    }
    Ok(())
}

pub(super) async fn require_assignable(
    state: &TrackerState,
    target: &TrackerTarget,
    held: &[String],
    username: &str,
    locale: Locale,
) -> Result<()> {
    if held.iter().any(|a| a == username) || state.core.can_be_assigned(target.uid.as_str(), username).await? {
        return Ok(());
    }
    bail!(DomainError::Invalid(i18n::invalid_assignee(locale, username)));
}
