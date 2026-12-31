//! The issue's event thread: what an edit changed, worked out from the
//! issue before and after the write, and appended once the write landed.

use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_events::{self, IssueEvent, IssueEventKind, IssueEvents};
use crate::storage::issues::{self, IssueMeta};
use anyhow::Result;
use futures::StreamExt;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::Viewer;
use gitquarry_wire::without_contents;
use std::collections::BTreeSet;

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
                issue = number, error = %without_contents(&err), "could not record an issue event");
        }
    }
}

/// Issues handled at once by [`record_merge_request_references`]: enough for
/// a text full of mentions to end within core's request timeout.
const REFERENCE_CONCURRENCY: usize = 8;

/// Records on each of `issues` that merge request `mr_number` mentions it,
/// once per merge request however often the mention is taken out and put
/// back. Best-effort per number, since the merge request is already stored:
/// one that names no issue is skipped, and one that can't be read is logged
/// and skipped.
pub async fn record_merge_request_references(
    state: &TrackerState,
    target: &TrackerTarget,
    mr_number: u64,
    issues: &BTreeSet<u64>,
    actor: &str,
) {
    futures::stream::iter(issues)
        .for_each_concurrent(REFERENCE_CONCURRENCY, |&number| async move {
            match lacks_reference(state, target, number, mr_number).await {
                Ok(true) => {
                    let kind = IssueEventKind::ReferencedByMergeRequest { number: mr_number };
                    record(state, target, number, actor, vec![kind]).await;
                }
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(target: "gitquarry_tracker::domain::issue::events", repo = %target.uid,
                        issue = number, error = %without_contents(&err),
                        "could not record a merge request's reference to an issue");
                }
            }
        })
        .await;
}

/// Whether `number` is an issue whose thread, as far as [`list`] reads it,
/// doesn't name `mr_number` as mentioning it yet.
async fn lacks_reference(state: &TrackerState, target: &TrackerTarget, number: u64, mr_number: u64) -> Result<bool> {
    let (issue, _etag) =
        issues::get_issue_unfiltered(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
    if issue.is_none() {
        return Ok(false);
    }
    let reference = IssueEventKind::ReferencedByMergeRequest { number: mr_number };
    let thread = issue_events::list_issue_events(&state.backend, &state.cipher, &target.uid, number).await?;
    Ok(thread.events.iter().all(|(_, event)| event.kind != reference))
}

/// The newest [`issue_events::MAX_EVENTS_READ`] events on `number`, see
/// [`issue_events::list_issue_events`]; `None` if it doesn't exist or `viewer`
/// may not see it. Whoever sees every issue still gets those of one that can't
/// be parsed.
pub async fn list(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
) -> Result<Option<IssueEvents>> {
    if super::get_many(state, target, viewer, &[number]).await?.is_empty() {
        return Ok(None);
    }
    issue_events::list_issue_events(&state.backend, &state.cipher, &target.uid, number)
        .await
        .map(Some)
}
