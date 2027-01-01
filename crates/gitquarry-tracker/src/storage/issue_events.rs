//! What happened to an issue besides its comments: one append-only thread
//! per issue under `issues/<number>/events`, beside `issues/<number>/comments`
//! and built on the same [`super::thread`] helper. `list_issues_unfiltered` skips both
//! because their names carry a `/`.

use crate::storage::REPOS_PREFIX;
use crate::storage::scan::Undecodable;
use crate::storage::thread::{Thread, append_to_thread, list_thread_tail};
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
    /// In minutes. Says who works out the time of the issue and when, so it isn't for
    /// everybody who sees the issue: `domain::issue::events` leaves it out.
    TimeEstimateChanged {
        from: Option<u32>,
        to: Option<u32>,
    },
    /// Moved by a user from an open state into the terminal `state`.
    Closed {
        state: String,
    },
    /// Moved into a terminal state because merge request `number` was
    /// merged, linked to close it or with `closes #N` in its text.
    ClosedByMergeRequest {
        number: u64,
    },
    /// Merge request `number` mentions this issue in its title or
    /// description.
    ReferencedByMergeRequest {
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
    /// This issue and `issue` are now related.
    RelatedAdded {
        issue: u64,
    },
    RelatedRemoved {
        issue: u64,
    },
    /// Linked to merge request `number`, or whether merging it closes this
    /// issue was chosen again.
    MergeRequestLinked {
        number: u64,
        closes: bool,
    },
    MergeRequestUnlinked {
        number: u64,
    },
    Locked,
    Unlocked,
    Pinned,
    Unpinned,
    MadeConfidential,
    MadePublic,
    /// Never written; what any unrecognised `type` reads as.
    #[default]
    #[serde(other)]
    Unknown,
}

impl IssueEventKind {
    /// The other issues it names.
    pub fn issues(&self) -> impl Iterator<Item = u64> {
        let (one, other) = match self {
            Self::ParentChanged { from, to } => (*from, *to),
            Self::BlocksAdded { issue }
            | Self::BlocksRemoved { issue }
            | Self::BlockedByAdded { issue }
            | Self::BlockedByRemoved { issue }
            | Self::RelatedAdded { issue }
            | Self::RelatedRemoved { issue } => (Some(*issue), None),
            // Each named, so that a new kind that names an issue isn't told to
            // whoever may not see it for having been left out here.
            Self::Renamed { .. }
            | Self::Labeled { .. }
            | Self::Unlabeled { .. }
            | Self::Assigned { .. }
            | Self::Unassigned { .. }
            | Self::MilestoneChanged { .. }
            | Self::PriorityChanged { .. }
            | Self::KindChanged { .. }
            | Self::EstimateChanged { .. }
            | Self::TimeEstimateChanged { .. }
            | Self::Closed { .. }
            | Self::ClosedByMergeRequest { .. }
            | Self::ReferencedByMergeRequest { .. }
            | Self::Reopened { .. }
            | Self::StateChanged { .. }
            | Self::MergeRequestLinked { .. }
            | Self::MergeRequestUnlinked { .. }
            | Self::Locked
            | Self::Unlocked
            | Self::Pinned
            | Self::Unpinned
            | Self::MadeConfidential
            | Self::MadePublic
            | Self::Unknown => (None, None),
        };
        one.into_iter().chain(other)
    }

    /// The event for whoever knows of no issue that `hidden` holds for: `None`
    /// if nothing happened as far as they can tell.
    pub fn without(self, hidden: impl Fn(u64) -> bool) -> Option<Self> {
        match self {
            Self::ParentChanged { from, to } => {
                let (from, to) = (from.filter(|n| !hidden(*n)), to.filter(|n| !hidden(*n)));
                (from != to).then_some(Self::ParentChanged { from, to })
            }
            kind => {
                let names_hidden = kind.issues().any(hidden);
                (!names_hidden).then_some(kind)
            }
        }
    }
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
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/issues/{number}/events")).without_history()
}

pub async fn add_issue_event(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    event: &IssueEvent,
) -> Result<()> {
    let collection = issue_events_collection(uid, number);
    append_to_thread(&collection, backend, cipher, event, "issue event").await?;
    Ok(())
}

/// The thread key of every event on `number`, oldest first. Costs one listing.
pub async fn list_issue_event_ids(backend: &dyn Backend, uid: &Uid, number: u64) -> Result<Vec<String>> {
    issue_events_collection(uid, number).list_names(backend).await
}

/// What one read of an issue's event thread returns.
#[derive(Debug, Default)]
pub struct IssueEvents {
    /// Oldest first, each with its thread key.
    pub events: Vec<(String, IssueEvent)>,
    /// Older events exist and weren't read.
    pub partial: bool,
    /// Events among those read that were decrypted but can't be parsed.
    /// Whoever shows the rest must show this too.
    pub unreadable: usize,
}

/// The newest [`MAX_EVENTS_READ`] events on `number`. One that can't be
/// parsed is logged and counted instead of failing the rest.
///
/// # Errors
///
/// The listing, or the first event that can't be read or decrypted: that is
/// the wrong key or tampering, not one damaged record.
pub async fn list_issue_events(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
    number: u64,
) -> Result<IssueEvents> {
    list_newest_issue_events(backend, cipher, uid, number, MAX_EVENTS_READ).await
}

/// [`list_issue_events`] with another cap than [`MAX_EVENTS_READ`].
pub async fn list_newest_issue_events(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
    number: u64,
    most: usize,
) -> Result<IssueEvents> {
    let thread = Thread {
        collection: issue_events_collection(uid, number),
        uid,
        what: format!("event of issue {number}"),
    };
    let (found, partial) = list_thread_tail(thread, backend.as_ref(), cipher, most, Undecodable::Skip).await?;
    Ok(IssueEvents {
        unreadable: found.undecodable.len(),
        events: found.items.into_iter().map(|(id, event, _etag)| (id, event)).collect(),
        partial,
    })
}
