/// `GET /_internal/issues/{number}/events` (webui → tracker): the newest
/// events on one issue, oldest first.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct IssueEventsDto {
    #[serde(default)]
    pub events: Vec<IssueEventDto>,
    /// Older events exist beyond the cap tracker reads (500) and were left
    /// out.
    #[serde(default)]
    pub partial: bool,
    /// As [`crate::PartialListing::unreadable`].
    #[serde(default)]
    pub unreadable: usize,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct IssueEventDto {
    /// The event's thread key: unique per issue, and sorting by it is
    /// chronological, which is how a timeline merges events with
    /// [`super::IssueCommentDto`]s.
    #[serde(default)]
    pub id: String,
    /// `None` on an event recorded before every route carried an actor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub kind: IssueEventKindDto,
}

/// Variants are only ever added; a webui older than its tracker reads a new
/// one as [`Self::Unknown`] and can skip it instead of failing the page.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IssueEventKindDto {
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
    /// In minutes. Only for whom [`super::TimeQuery`] lets read the time of whoever
    /// changed it.
    TimeEstimateChanged {
        from: Option<u32>,
        to: Option<u32>,
    },
    /// Closed by hand into the terminal `state`.
    Closed {
        state: String,
    },
    /// Closed by merging merge request `number`.
    ClosedByMergeRequest {
        number: u64,
    },
    /// Merge request `number` mentions the issue in its title or description.
    ReferencedByMergeRequest {
        number: u64,
    },
    Reopened {
        state: String,
    },
    /// Between two open or two terminal states.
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
    /// Linked to merge request `number`, or whether merging it closes the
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
    #[default]
    #[serde(other)]
    Unknown,
}

use serde::{Deserialize, Serialize};
