/// The body of every non-2xx answer from tracker's loopback API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerErrorBody {
    /// Written for the person who made the request on a 4xx, a fixed
    /// sentence otherwise.
    pub error: String,
    /// Set only where a caller has to react to the refusal itself rather
    /// than show its text; an older tracker never sends one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<TrackerErrorCode>,
}

/// Why tracker refused a request, for the refusals a caller acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TrackerErrorCode {
    /// `409`: the entity changed after the `version` the edit carried was
    /// read, and nothing was written.
    EditConflict,
    /// `409`: the write would take the repo past a fixed cap (pinned
    /// issues), and nothing was written.
    LimitReached,
    /// `409`: the request is good, but the bucket can still be opened by a
    /// release that would show a confidential issue to anyone, or that knows
    /// nothing of the questions on one, its time or its time estimate. Nothing was written; core raises the
    /// reader floor and asks again.
    ReaderFloor,
    /// `403`: the repo is archived, so nothing of its issues, board or
    /// milestones changes, and nothing was written.
    Archived,
    /// A code from a newer tracker than this build knows, so a version skew
    /// between the two binaries doesn't turn a refusal into a parse error.
    #[serde(other)]
    Unknown,
}

use serde::{Deserialize, Serialize};
