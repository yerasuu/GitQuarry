//! What happened to an issue besides its comments: one append-only thread
//! per issue under `issues/<number>/events`, beside `issues/<number>/comments`
//! and built on the same [`super::thread`] helper. `list_issues` skips both
//! because their names carry a `/`.

use crate::storage::REPOS_PREFIX;
use crate::storage::thread::{append_to_thread, list_thread_tail};
use anyhow::Result;
use gitquarry_wire::Uid;
use s3db::{Backend, Collection};
use s3db_crypto::Cipher;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// One change, as stored. Variants are only ever added: a tracker that
/// meets a `type` it doesn't know (written by a newer one, then rolled back)
/// reads it as [`Self::Unknown`] instead of failing the whole thread.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IssueEventKind {
    Renamed {
        from: String,
        to: String,
    },
    Labeled {
        label: String,
    },
    Unlabeled {
        label: String,
    },
    Assigned {
        user: String,
    },
    Unassigned {
        user: String,
    },
    /// `None` on either side is "no milestone".
    MilestoneChanged {
        from: Option<u64>,
        to: Option<u64>,
    },
    PriorityChanged {
        from: Option<String>,
        to: Option<String>,
    },
    KindChanged {
        from: Option<String>,
        to: Option<String>,
    },
    EstimateChanged {
        from: Option<u32>,
        to: Option<u32>,
    },
    /// Moved by a user from an open state into the terminal `state`.
    Closed {
        state: String,
    },
    /// Moved into a terminal state because merge request `number` was
    /// merged with `closes #N` in its text.
    ClosedByMergeRequest {
        number: u64,
    },
    /// Moved from a terminal state into the open `state`.
    Reopened {
        state: String,
    },
    /// Moved between two states that are both open or both terminal.
    StateChanged {
        from: String,
        to: String,
    },
    /// `None` on either side is "no parent".
    ParentChanged {
        from: Option<u64>,
        to: Option<u64>,
    },
    /// This issue now blocks `issue`.
    BlocksAdded {
        issue: u64,
    },
    BlocksRemoved {
        issue: u64,
    },
    /// This issue is now blocked by `issue`.
    BlockedByAdded {
        issue: u64,
    },
    BlockedByRemoved {
        issue: u64,
    },
    Locked,
    Unlocked,
    Pinned,
    Unpinned,
    /// Never written; what any unrecognised `type` reads as.
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct IssueEvent {
    /// Who made the change, as the caller presented it; `None` on an event
    /// written before every route carried an actor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub kind: IssueEventKind,
}

/// The most events one read returns. Every edit can add several, and an
/// issue page reads the thread on every view, so a busy issue would
/// otherwise make each view cost one get per event it ever had.
pub const MAX_EVENTS_READ: usize = 500;

fn issue_events_collection(uid: &Uid, number: u64) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/issues/{number}/events"))
}

pub async fn add_issue_event(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    event: &IssueEvent,
) -> Result<()> {
    let collection = issue_events_collection(uid, number);
    append_to_thread(&collection, backend, cipher, event, "issue event").await
}

/// The newest [`MAX_EVENTS_READ`] events on `number`, oldest first, each
/// with its thread key, and whether older ones were left out. An event that
/// fails to read is left out as well.
pub async fn list_issue_events(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
    number: u64,
) -> Result<(Vec<(String, IssueEvent)>, bool)> {
    let (events, truncated) =
        list_thread_tail(issue_events_collection(uid, number), backend, cipher, MAX_EVENTS_READ).await?;
    Ok((
        events.into_iter().map(|(id, event, _etag)| (id, event)).collect(),
        truncated,
    ))
}
