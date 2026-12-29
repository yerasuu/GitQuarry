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
    IssueRefDto, IssueSummary, MAX_ISSUE_ASSIGNEES, MAX_ISSUE_LABELS, MilestoneStatus, kind_nests_under,
};

fn refused(message: String) -> ApiError {
    ApiError::new(ErrorCode::InvalidParameter, message)
}

async fn config(gate: &Gate<'_>) -> Result<RepoConfig, ApiError> {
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
pub(super) async fn check_choices(
    gate: &Gate<'_>,
    issue: &IssueSummary,
    current: &IssueSummary,
) -> Result<(), ApiError> {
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

/// Refuses a new kind of `issue` whose level doesn't fit under its parent's or
/// over one of its children's, with the kinds that `earlier` leaves them. The
/// tracker lists the first 100 children only, so one after those is refused by
/// the write alone.
///
/// # Errors
///
/// `invalid_parameter` for such a kind; a failed read of the repo's config or
/// of the issue's relations.
async fn check_levels(
    gate: &Gate<'_>,
    issue: &IssueSummary,
    current: &IssueSummary,
    earlier: &Previewed,
) -> Result<(), ApiError> {
    if issue.kind.is_none() || issue.kind == current.kind {
        return Ok(());
    }
    let relations = tracker_client::issue_relations(gate.link, &gate.target.resolved.uid, issue.number)
        .await
        .map_err(|e| tracker_error(&e))?
        .unwrap_or_default();
    let config = config(gate).await?;
    let kinds = config.effective_issue_kinds();
    let placed = |other: &IssueRefDto| {
        let kind = earlier
            .0
            .get(&other.number)
            .map_or(&other.kind, |previewed| &previewed.kind);
        (other.number, kind.clone())
    };
    let own = || (issue.number, issue.kind.clone());
    let parent = relations
        .ancestors
        .last()
        .filter(|parent| issue.parent == Some(parent.number))
        .map(|parent| (own(), placed(parent)));
    let children = relations.children.issues.iter().map(|child| (placed(child), own()));
    for ((child, child_kind), (parent, parent_kind)) in parent.into_iter().chain(children) {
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
    Ok(())
}

/// Refuses what the tracker would of an edit that takes `current` to
/// `issue`: a label, assignee, milestone, priority or kind the repo doesn't
/// have, too many of them, or a kind that doesn't fit the issue's place in the
/// hierarchy once the operations in `earlier` are done.
///
/// # Errors
///
/// `invalid_parameter` for the first one found; a failed read of the repo's
/// config, an account, the milestone or the issue's relations.
pub(super) async fn check_edit(
    ctx: &AppContext,
    gate: &Gate<'_>,
    issue: &IssueSummary,
    current: &IssueSummary,
    earlier: &Previewed,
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
            tracker_client::get_milestone(gate.link, uid, number)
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
    check_choices(gate, issue, current).await?;
    check_levels(gate, issue, current, earlier).await
}
