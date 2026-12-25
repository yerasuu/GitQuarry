//! What core pushes to `gitquarry-tracker` about a merge request that was
//! just written, in the background: tracker being down, slow or refusing
//! never fails or delays the change that caused the push, it is only logged.

use crate::app::{AppContext, ResolvedRepo};
use crate::storage::merge_requests::MergeRequestMeta;
use gitquarry_wire::ipc::SignedRequestBuilderExt;
use gitquarry_wire::mentions::{MentionKind, mentioned_numbers};
use gitquarry_wire::tracker::{MergeRequestMergedNotification, MergeRequestReferencedNotification};
use serde::Serialize;
use std::collections::BTreeSet;
use tracing::warn;

/// Tells tracker to close the issues `mr`'s text closes. Whether a merge
/// into this branch closes any is the caller's to decide.
pub(super) fn merged(ctx: &AppContext, target: &ResolvedRepo, mr: &MergeRequestMeta, merged_by: &str) {
    let notification = MergeRequestMergedNotification {
        repo_uid: target.uid.clone(),
        mr_number: mr.number,
        actor: merged_by.to_string(),
        title: mr.title.clone(),
        description: mr.description.clone(),
    };
    push(ctx, "merge-request-merged", &notification);
}

/// The issues `mr`'s title and description mention as `#N`.
pub(super) fn mentioned_issues(mr: &MergeRequestMeta) -> BTreeSet<u64> {
    mentioned_numbers(&format!("{}\n{}", mr.title, mr.description), MentionKind::Issue)
}

/// Tells tracker that `actor` made merge request `number` mention `issues`.
/// Pass only those it didn't mention before: an edit of something else would
/// name its author as who mentioned them.
pub(super) fn referenced(ctx: &AppContext, target: &ResolvedRepo, number: u64, issues: BTreeSet<u64>, actor: &str) {
    if issues.is_empty() {
        return;
    }
    let notification = MergeRequestReferencedNotification {
        repo_uid: target.uid.clone(),
        mr_number: number,
        actor: actor.to_string(),
        issues,
    };
    push(ctx, "merge-request-referenced", &notification);
}

fn push(ctx: &AppContext, route: &'static str, notification: &impl Serialize) {
    let Some(tracker) = &ctx.tracker else {
        return;
    };
    let url = format!("{}/_internal/tracker/{route}", tracker.base_url.trim_end_matches('/'));
    let req = tracker
        .http
        .post(&url)
        .signed(&tracker.internal_token)
        .json(notification);
    ctx.shutdown.spawn(async move {
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => {
                warn!(route, status = %resp.status(), "gitquarry-tracker refused a merge request notification");
            }
            Err(e) => warn!(route, error = %e, "couldn't notify gitquarry-tracker of a merge request"),
        }
    });
}
