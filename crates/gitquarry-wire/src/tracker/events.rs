/// `POST /_internal/tracker/event` (tracker → core): tracker's own domain
/// events, forwarded so core's single `EventBus` stays the one source of
/// truth for "one event source, many consumers" (webhooks, future
/// automation) — see `docs/webhooks-concept.md`'s own Phase 1 for why that
/// invariant matters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerEvent {
    pub repo_uid: crate::Uid,
    pub kind: TrackerEventKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrackerEventKind {
    IssueOpened {
        number: u64,
    },
    IssueClosed {
        number: u64,
    },
    /// Added after `IssueClosed`: a core that predates it answers 400 (the
    /// tracker only logs transport errors), so the event is lost, never mis-read.
    IssueReopened {
        number: u64,
    },
}

/// `POST /_internal/tracker/merge-request-merged` (core → tracker): pushed
/// right after a merge, carrying enough of the MR's own text for tracker's
/// issue-auto-close parse — core's push includes title/description directly
/// so tracker never needs a round trip back to ask for them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeRequestMergedNotification {
    pub repo_uid: crate::Uid,
    pub mr_number: u64,
    /// Who merged it: the actor of each issue event the auto-close records.
    pub actor: String,
    pub title: String,
    pub description: String,
}

/// `POST /_internal/tracker/merge-request-referenced` (core → tracker): pushed
/// once a merge request is stored whose title or description mentions issues
/// it didn't mention before. It carries no text of the merge request: an
/// issue's history is read with `tracker:*` scopes alone, which don't reach
/// merge requests.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeRequestReferencedNotification {
    pub repo_uid: crate::Uid,
    pub mr_number: u64,
    /// Who wrote the mention: the actor of each issue event it records.
    pub actor: String,
    /// The issues newly mentioned; a number that names no issue is skipped.
    pub issues: BTreeSet<u64>,
}

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
