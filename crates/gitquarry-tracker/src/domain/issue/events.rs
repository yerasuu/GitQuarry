//! The issue's event thread: what an edit changed, worked out from the
//! issue before and after the write, and appended once the write landed.

use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_events::{self, IssueEvent, IssueEventKind};
use crate::storage::issues::IssueMeta;
use anyhow::Result;
use gitquarry_wire::time::now_stamp;

/// The events that turn `before` into `after`, for the fields an edit can
/// change: title, labels, assignees, milestone, priority, kind, estimate,
/// parent and dependencies. Labels, assignees and each dependency list give
/// one event per entry added or removed, in the order `after` (added) or
/// `before` (removed) holds them; reordering alone gives none. The body and
/// the state are not compared: a state move records its own event.
pub fn diff(before: &IssueMeta, after: &IssueMeta) -> Vec<IssueEventKind> {
    let mut events = Vec::new();
    if before.title != after.title {
        events.push(IssueEventKind::Renamed {
            from: before.title.clone(),
            to: after.title.clone(),
        });
    }
    for label in after.labels.iter().filter(|l| !before.labels.contains(l)) {
        events.push(IssueEventKind::Labeled { label: label.clone() });
    }
    for label in before.labels.iter().filter(|l| !after.labels.contains(l)) {
        events.push(IssueEventKind::Unlabeled { label: label.clone() });
    }
    for user in after.assignees.iter().filter(|u| !before.assignees.contains(u)) {
        events.push(IssueEventKind::Assigned { user: user.clone() });
    }
    for user in before.assignees.iter().filter(|u| !after.assignees.contains(u)) {
        events.push(IssueEventKind::Unassigned { user: user.clone() });
    }
    if before.milestone != after.milestone {
        events.push(IssueEventKind::MilestoneChanged {
            from: before.milestone,
            to: after.milestone,
        });
    }
    if before.priority != after.priority {
        events.push(IssueEventKind::PriorityChanged {
            from: before.priority.clone(),
            to: after.priority.clone(),
        });
    }
    if before.kind != after.kind {
        events.push(IssueEventKind::KindChanged {
            from: before.kind.clone(),
            to: after.kind.clone(),
        });
    }
    if before.estimate != after.estimate {
        events.push(IssueEventKind::EstimateChanged {
            from: before.estimate,
            to: after.estimate,
        });
    }
    if before.parent != after.parent {
        events.push(IssueEventKind::ParentChanged {
            from: before.parent,
            to: after.parent,
        });
    }
    for &issue in after.blocks.iter().filter(|n| !before.blocks.contains(n)) {
        events.push(IssueEventKind::BlocksAdded { issue });
    }
    for &issue in before.blocks.iter().filter(|n| !after.blocks.contains(n)) {
        events.push(IssueEventKind::BlocksRemoved { issue });
    }
    for &issue in after.blocked_by.iter().filter(|n| !before.blocked_by.contains(n)) {
        events.push(IssueEventKind::BlockedByAdded { issue });
    }
    for &issue in before.blocked_by.iter().filter(|n| !after.blocked_by.contains(n)) {
        events.push(IssueEventKind::BlockedByRemoved { issue });
    }
    events
}

/// Appends `kinds` to `number`'s thread, all stamped now and by `actor`,
/// the user core resolved for the request.
/// Call it only after the change itself was written. Never fails: the
/// change already landed, and losing its history line is better than
/// telling the user an edit failed that didn't, so a failed append is
/// logged and dropped.
pub async fn record(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    actor: &str,
    kinds: Vec<IssueEventKind>,
) {
    if kinds.is_empty() {
        return;
    }
    let created_at = now_stamp();
    let appends = kinds.into_iter().map(|kind| {
        let event = IssueEvent {
            actor: Some(actor.to_string()),
            created_at: created_at.clone(),
            kind,
        };
        async move {
            issue_events::add_issue_event(state.backend.as_ref(), &state.cipher, &target.uid, number, &event).await
        }
    });
    for result in futures::future::join_all(appends).await {
        if let Err(err) = result {
            tracing::warn!(target: "gitquarry_tracker::domain::issue::events", repo = %target.uid,
                issue = number, error = %format!("{err:#}"), "could not record an issue event");
        }
    }
}

/// The newest [`issue_events::MAX_EVENTS_READ`] events on `number`, oldest
/// first, each with its id, and whether older ones were left out. A missing
/// issue has no events, not an error.
pub async fn list(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
) -> Result<(Vec<(String, IssueEvent)>, bool)> {
    issue_events::list_issue_events(&state.backend, &state.cipher, &target.uid, number).await
}
