//! What a dry run of filing or editing an issue is refused for.
//!
//! Mirrors `gitquarry-tracker`'s `domain::issue`: the same checks, in its
//! order and with its messages, so that a dry run says what the write would.

use super::Previewed;
use crate::api::error::{ApiError, ErrorCode};
use crate::api::tracker::{Gate, tracker_error};
use crate::app::AppContext;
use crate::storage::entities::RepoConfig;
use crate::tracker_client;
use gitquarry_i18n::{Locale, shared};
use gitquarry_wire::tracker::{
    IssueRefDto, IssueRelationsDto, IssueSummary, MAX_ISSUE_ASSIGNEES, MAX_ISSUE_LABELS, MAX_ISSUE_PARENT_DEPTH,
    MilestoneStatus, kind_nests_under,
};
use std::collections::BTreeMap;

fn refused(message: String) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, message)
}

pub(super) async fn config(gate: &Gate<'_>) -> Result<RepoConfig, ApiError> {
    let (config, _etag) = gate
        .target
        .resolved
        .remote
        .get_repo_config()
        .await
        .map_err(|e| ApiError::internal(&e))?;
    Ok(config)
}

/// Refuses a priority or kind of `issue` that the repo doesn't have, unless
/// `current` holds it already: one taken off the repo's list stays on its
/// issues.
///
/// # Errors
///
/// `invalid_parameter` for such an id; a failed read of the repo's config.
async fn check_choices(gate: &Gate<'_>, issue: &IssueSummary, current: &IssueSummary) -> Result<(), ApiError> {
    let priority = issue.priority.as_ref().filter(|_| issue.priority != current.priority);
    let kind = issue.kind.as_ref().filter(|_| issue.kind != current.kind);
    if priority.is_none() && kind.is_none() {
        return Ok(());
    }
    let config = config(gate).await?;
    if let Some(id) = priority
        && !config.effective_issue_priorities().iter().any(|c| c.id == *id)
    {
        return Err(refused(shared::tracker::unknown_priority(Locale::En, id)));
    }
    if let Some(id) = kind
        && !config.effective_issue_kinds().iter().any(|c| c.id == *id)
    {
        return Err(refused(shared::tracker::unknown_kind(Locale::En, id)));
    }
    Ok(())
}

/// Refuses a new parent of `issue` that the repo doesn't have, or that would
/// form a loop or too deep a chain, with the parents that `earlier` leaves.
///
/// # Errors
///
/// `invalid_parameter` for such a parent; a failed read of an issue above it.
async fn check_parent(
    gate: &Gate<'_>,
    issue: &IssueSummary,
    current: &IssueSummary,
    earlier: &Previewed,
) -> Result<(), ApiError> {
    let Some(parent) = issue.parent.filter(|_| issue.parent != current.parent) else {
        return Ok(());
    };
    if parent == issue.number {
        return Err(refused(shared::tracker::relation_to_itself(Locale::En)));
    }
    let mut next = parent;
    for _ in 0..MAX_ISSUE_PARENT_DEPTH {
        if next == issue.number {
            return Err(refused(shared::tracker::parent_cycle(Locale::En, parent, issue.number)));
        }
        let above = match earlier.issue(gate, next, None).await {
            Ok(found) => found.parent,
            Err(e) if e.code() == ErrorCode::NotFound => {
                if next == parent {
                    return Err(refused(shared::tracker::relation_unknown_issue(Locale::En, parent)));
                }
                None
            }
            Err(e) => return Err(e),
        };
        let Some(above) = above else {
            return Ok(());
        };
        next = above;
    }
    Err(refused(shared::tracker::parent_chain_too_deep(
        Locale::En,
        MAX_ISSUE_PARENT_DEPTH,
    )))
}

/// Refuses a new kind or parent of `issue` that breaks the levels: its kind has
/// to fit under its parent's and, when it is the kind that changes, over every
/// child's, with the kinds and parents that `earlier` leaves them. The tracker
/// lists the first 100 children only, so one after those is refused by the
/// write alone.
///
/// # Errors
///
/// `invalid_parameter` for such a kind or parent; a failed read of the repo's
/// config, of the parent or of the issue's relations.
async fn check_levels(
    gate: &Gate<'_>,
    issue: &IssueSummary,
    current: &IssueSummary,
    earlier: &Previewed,
) -> Result<(), ApiError> {
    let new_kind = issue.kind != current.kind;
    let new_parent = issue.parent != current.parent;
    if issue.kind.is_none() || !(new_kind || new_parent) {
        return Ok(());
    }
    let relations = if new_kind {
        tracker_client::issue_relations(gate.link, &gate.target.resolved.uid, &gate.viewer, issue.number)
            .await
            .map_err(|e| tracker_error(&e))?
            .unwrap_or_default()
    } else {
        IssueRelationsDto::default()
    };
    let placed = |other: &IssueRefDto| {
        let kind = earlier
            .by_number
            .get(&other.number)
            .map_or(&other.kind, |previewed| &previewed.kind);
        (other.number, kind.clone())
    };
    let parent = match issue.parent {
        // The stored relations don't tell of a parent that isn't stored.
        Some(number) if new_parent || earlier.by_number.contains_key(&issue.number) => {
            match earlier.issue(gate, number, None).await {
                Ok(parent) => Some((number, parent.kind)),
                // An issue may keep a parent that is gone, as in the tracker.
                Err(e) if e.code() == ErrorCode::NotFound => None,
                Err(e) => return Err(e),
            }
        }
        Some(number) => relations
            .ancestors
            .last()
            .filter(|parent| parent.number == number)
            .map(placed),
        None => None,
    };
    let mut children = BTreeMap::new();
    if new_kind {
        children.extend(relations.children.issues.iter().map(placed));
        for (number, previewed) in &earlier.by_number {
            if previewed.parent == Some(issue.number) {
                children.insert(*number, previewed.kind.clone());
            } else {
                children.remove(number);
            }
        }
    }
    let own = || (issue.number, issue.kind.clone());
    let pairs = parent
        .map(|parent| (own(), parent))
        .into_iter()
        .chain(children.into_iter().map(|child| (child, own())));
    let config = config(gate).await?;
    let kinds = config.effective_issue_kinds();
    for ((child, child_kind), (parent, parent_kind)) in pairs {
        if !kind_nests_under(&kinds, child_kind.as_deref(), parent_kind.as_deref()) {
            return Err(refused(shared::tracker::kind_level_refused(
                Locale::En,
                child,
                &child_kind.unwrap_or_default(),
                parent,
                &parent_kind.unwrap_or_default(),
            )));
        }
    }
    if new_kind
        && let Some(filed) = earlier.filed.iter().find(|filed| {
            filed.parent == Some(issue.number)
                && !kind_nests_under(&kinds, filed.kind.as_deref(), issue.kind.as_deref())
        })
    {
        return Err(unnumbered_level_refused(
            filed,
            issue.number,
            issue.kind.as_deref().unwrap_or_default(),
        ));
    }
    Ok(())
}

/// The refusal of `child`, not filed yet, under `parent`.
fn unnumbered_level_refused(child: &IssueSummary, parent: u64, parent_kind: &str) -> ApiError {
    refused(shared::tracker::new_kind_level_refused(
        Locale::En,
        child.kind.as_deref().unwrap_or_default(),
        parent,
        parent_kind,
    ))
}

/// Refuses what the tracker would of filing `issue`: a priority or kind the
/// repo doesn't have, or a parent that it can't have or whose kind's level
/// isn't above its own, once the operations in `earlier` are done.
///
/// # Errors
///
/// `invalid_parameter` for the first one found; a failed read of the repo's
/// config, an account, the milestone or an issue above.
pub(super) async fn check_create(
    ctx: &AppContext,
    gate: &Gate<'_>,
    issue: &IssueSummary,
    earlier: &Previewed,
) -> Result<(), ApiError> {
    let nothing = IssueSummary::default();
    check_names(ctx, gate, issue, &nothing).await?;
    check_choices(gate, issue, &nothing).await?;
    check_parent(gate, issue, &nothing, earlier).await?;
    let (Some(kind), Some(number)) = (&issue.kind, issue.parent) else {
        return Ok(());
    };
    let parent = earlier.issue(gate, number, None).await?;
    let config = config(gate).await?;
    let kinds = config.effective_issue_kinds();
    if kind_nests_under(&kinds, Some(kind), parent.kind.as_deref()) {
        return Ok(());
    }
    Err(unnumbered_level_refused(
        issue,
        number,
        parent.kind.as_deref().unwrap_or_default(),
    ))
}

/// Refuses what the tracker would of an edit that takes `current` to
/// `issue`: a label, assignee, milestone, priority or kind the repo doesn't
/// have, too many of them, a parent it can't have, or a kind that doesn't fit
/// the issue's place in the hierarchy once the operations in `earlier` are done.
///
/// # Errors
///
/// `invalid_parameter` for the first one found; a failed read of the repo's
/// config, an account, the milestone, an issue above or the issue's relations.
pub(super) async fn check_edit(
    ctx: &AppContext,
    gate: &Gate<'_>,
    issue: &IssueSummary,
    current: &IssueSummary,
    earlier: &Previewed,
) -> Result<(), ApiError> {
    check_names(ctx, gate, issue, current).await?;
    check_parent(gate, issue, current, earlier).await?;
    check_choices(gate, issue, current).await?;
    check_levels(gate, issue, current, earlier).await
}

/// The labels, assignees and milestone of [`check_edit`].
async fn check_names(
    ctx: &AppContext,
    gate: &Gate<'_>,
    issue: &IssueSummary,
    current: &IssueSummary,
) -> Result<(), ApiError> {
    if issue.labels.len() > MAX_ISSUE_LABELS {
        return Err(refused(format!("too many labels (max {MAX_ISSUE_LABELS})")));
    }
    if issue.assignees.len() > MAX_ISSUE_ASSIGNEES {
        return Err(refused(format!("too many assignees (max {MAX_ISSUE_ASSIGNEES})")));
    }
    if !issue.labels.is_empty() {
        let known = config(gate).await?.labels;
        if let Some(name) = issue.labels.iter().find(|name| !known.iter().any(|l| l.name == **name)) {
            return Err(refused(shared::repo::unknown_label(Locale::En, name)));
        }
    }
    let uid = &gate.target.resolved.uid;
    let milestone = match issue.milestone {
        Some(number) => Some(
            tracker_client::get_milestone(gate.link, uid, &gate.viewer, number)
                .await
                .map_err(|e| tracker_error(&e))?
                .ok_or_else(|| refused(shared::tracker::milestone_not_found(Locale::En, number)))?,
        ),
        None => None,
    };
    for username in issue.assignees.iter().filter(|name| !current.assignees.contains(name)) {
        let full_name = &gate.target.full_name;
        let assignable = crate::domain::repo::holds_grant(ctx, full_name, uid, username)
            .await
            .map_err(|e| ApiError::internal(&e))?;
        if !assignable {
            return Err(refused(shared::repo::invalid_assignee(Locale::En, username)));
        }
    }
    if let Some(milestone) = milestone
        && milestone.status == MilestoneStatus::Closed
        && current.milestone != Some(milestone.number)
    {
        return Err(refused(shared::tracker::milestone_closed_to_issues(
            Locale::En,
            milestone.number,
        )));
    }
    Ok(())
}
