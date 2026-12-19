//! DTOs crossing the `gitquarry-webui` ↔ `gitquarry-tracker` loopback
//! boundary (`docs/tracker-binary-split-concept.md`) — issue/board/milestone
//! read shapes plus their write requests, each write request carrying the
//! already-decided actor explicitly since `gitquarry-tracker` itself has no
//! session/CSRF concept of its own (`webui` is the only caller, and it
//! already did the permission check before reaching here).

use serde::{Deserialize, Serialize};

/// The id every issue written before workflow states existed is in while
/// open, and the non-terminal half of [`default_workflow_states`].
pub const OPEN_STATE_ID: &str = "open";
/// The closed counterpart of [`OPEN_STATE_ID`].
pub const CLOSED_STATE_ID: &str = "closed";

/// One state of a repo's issue workflow, stored in core's
/// `RepoConfig.workflow_states` and read by tracker over
/// `GET /_internal/repos/workflow-states`. `id` never changes once created
/// (issues store it), `name` is free to rename. Whether an issue counts as
/// open or closed (milestone counters, the open/closed filters, `closes #N`)
/// is `terminal`, nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowState {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub terminal: bool,
}

/// What a repo that never edited its workflow uses: the `open`/`closed` pair
/// issues had before states were configurable, so such a repo behaves
/// exactly as it did.
pub fn default_workflow_states() -> Vec<WorkflowState> {
    vec![
        WorkflowState {
            id: OPEN_STATE_ID.to_string(),
            name: "Open".to_string(),
            terminal: false,
        },
        WorkflowState {
            id: CLOSED_STATE_ID.to_string(),
            name: "Closed".to_string(),
            terminal: true,
        },
    ]
}

/// One entry of a repo's issue priorities or kinds, stored in core's
/// `RepoConfig.issue_priorities`/`issue_kinds`. Same contract as
/// [`WorkflowState`]: issues store `id`, so it never changes once created,
/// and `name` is free to rename. In the priority list, list order is
/// priority order, first highest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueChoice {
    pub id: String,
    pub name: String,
}

fn choices(entries: &[(&str, &str)]) -> Vec<IssueChoice> {
    entries
        .iter()
        .map(|(id, name)| IssueChoice {
            id: (*id).to_string(),
            name: (*name).to_string(),
        })
        .collect()
}

/// What a repo that never edited its priorities offers.
pub fn default_issue_priorities() -> Vec<IssueChoice> {
    choices(&[
        ("urgent", "Urgent"),
        ("high", "High"),
        ("medium", "Medium"),
        ("low", "Low"),
    ])
}

/// What a repo that never edited its kinds offers.
pub fn default_issue_kinds() -> Vec<IssueChoice> {
    choices(&[("bug", "Bug"), ("feature", "Feature"), ("task", "Task")])
}

/// One repo label with its colour, as core's `GET /_internal/repos/labels`
/// lists it next to the bare names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoLabelColor {
    pub name: String,
    pub color: String,
}

/// `GET /_internal/repos/issue-fields` (tracker → core): the repo's
/// effective priorities and kinds, defaults already applied, so neither list
/// is ever empty.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IssueFieldChoices {
    #[serde(default)]
    pub priorities: Vec<IssueChoice>,
    #[serde(default)]
    pub kinds: Vec<IssueChoice>,
}

/// `GET /_internal/issues/field-ids` (webui → tracker): every priority and
/// kind id at least one issue holds, what the settings page refuses to drop.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IssueFieldIdsInUse {
    #[serde(default)]
    pub priorities: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub kinds: std::collections::BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum IssueStatus {
    #[default]
    Open,
    Closed,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct IssueSummary {
    #[serde(default)]
    pub number: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// Derived from [`Self::state`]'s `terminal` flag by tracker, which is
    /// what every open/closed consumer reads.
    #[serde(default)]
    pub status: IssueStatus,
    /// The issue's [`WorkflowState::id`]; may name a state the repo has
    /// since deleted, which reads as open.
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub assignees: Vec<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub milestone: Option<u64>,
    /// As stored on this issue alone: `blocks`/`blocked_by` may lack the
    /// half of a pair whose mirror write never landed. What a page displays
    /// is [`IssueRelationsDto`], which reads both sides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate: Option<u32>,
    /// An [`IssueChoice::id`] of the repo's priorities; may name one the
    /// repo has since removed, which a page shows as the bare id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    /// As [`Self::priority`], for the repo's kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    /// Who closed the issue and when, as stored; `None` while open. See
    /// [`gitquarry_tracker::storage::issues::IssueMeta::closed_by`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
}

/// Another issue as an issue page lists it: enough to link it and say
/// whether it is still open.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct IssueRefDto {
    #[serde(default)]
    pub number: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub status: IssueStatus,
}

/// A list cut at a fixed size. `partial` says the cut happened, so a page
/// can say the list is incomplete instead of passing it off as everything.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct IssueRefsDto {
    #[serde(default)]
    pub issues: Vec<IssueRefDto>,
    #[serde(default)]
    pub partial: bool,
}

/// What an issue page shows about the issues around it, worked out by
/// tracker from one scan of the repo's issues at read time.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct IssueRelationsDto {
    /// Root first, ending with the direct parent.
    #[serde(default)]
    pub ancestors: Vec<IssueRefDto>,
    #[serde(default)]
    pub children: IssueRefsDto,
    /// Both sides of each pair: an issue listing this one in its `blocks`
    /// is here even if this one's `blocked_by` lost it.
    #[serde(default)]
    pub blocked_by: Vec<IssueRefDto>,
    #[serde(default)]
    pub blocks: Vec<IssueRefDto>,
    /// Issues whose body mentions this issue's `#N`.
    #[serde(default)]
    pub mentioned_in: IssueRefsDto,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct IssueCommentDto {
    /// The thread storage key — what a follow-up edit/delete addresses this
    /// comment by, same "the thread key is the comment's only id" shape
    /// `gitquarry-tracker`'s own `storage::thread` module already has.
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CardRefDto {
    Issue(u64),
    MergeRequest(u64),
    Note(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardCardDto {
    pub id: u64,
    pub card: CardRefDto,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BoardColumnDto {
    pub name: String,
    pub cards: Vec<BoardCardDto>,
    /// May name a state the repo has since deleted; the column then acts
    /// unbound.
    #[serde(default)]
    pub bound_state: Option<String>,
    #[serde(default)]
    pub wip_limit: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BoardStateDto {
    pub columns: Vec<BoardColumnDto>,
    #[serde(default)]
    pub next_card_id: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MilestoneStatus {
    #[default]
    Open,
    Closed,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct MilestoneSummaryDto {
    #[serde(default)]
    pub number: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub due_date: String,
    /// `YYYY-MM-DD`, empty when the milestone has no start date; an older
    /// tracker omits it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub start_date: String,
    /// Open and past its `due_date`; computed by tracker so every reader
    /// agrees on the day. An older tracker omits it, which reads as `false`.
    #[serde(default)]
    pub overdue: bool,
    #[serde(default)]
    pub status: MilestoneStatus,
    #[serde(default)]
    pub open_issues: u32,
    #[serde(default)]
    pub closed_issues: u32,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateIssueRequest {
    pub title: String,
    pub body: String,
    pub actor: String,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
}

/// `POST /_internal/issues/{number}/close`: the same already-decided
/// identity `webui` resolves for every other write, recorded on the issue
/// as who closed it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloseIssueRequest {
    pub actor: String,
}

/// Replaces every field it carries; `None` clears `milestone`, `priority`
/// and `kind`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditIssueRequest {
    pub title: String,
    pub body: String,
    pub labels_csv: String,
    pub assignees_csv: String,
    pub milestone: Option<u64>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
}

/// One field of an issue changed on its own
/// (`POST /_internal/issues/{number}/change`): what a bulk action on the
/// issue list applies to each selected issue. Tracker reads and writes the
/// issue under one CAS, leaving every other field as stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", content = "value", rename_all = "snake_case")]
pub enum IssueChangeRequest {
    AddLabel(String),
    RemoveLabel(String),
    /// `None` leaves the issue unassigned.
    SetAssignee(Option<String>),
    /// `None` takes the issue off its milestone.
    SetMilestone(Option<u64>),
    /// Replaces every label.
    SetLabels(Vec<String>),
    /// Replaces every assignee.
    SetAssignees(Vec<String>),
    /// `None` clears it.
    SetPriority(Option<String>),
    /// `None` clears it.
    SetKind(Option<String>),
    /// `None` clears it.
    SetEstimate(Option<u32>),
}

/// Replaces an issue's parent, dependencies and estimate whole: an empty
/// list or `None` clears that field.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EditIssueRelationsRequest {
    #[serde(default)]
    pub parent: Option<u64>,
    #[serde(default)]
    pub blocks: Vec<u64>,
    #[serde(default)]
    pub blocked_by: Vec<u64>,
    #[serde(default)]
    pub estimate: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransitionIssueRequest {
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddIssueCommentRequest {
    pub actor: String,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditIssueCommentRequest {
    pub actor: String,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteIssueCommentRequest {
    pub actor: String,
    /// Same "caller already resolved this" posture every field here has —
    /// `webui`'s own `require_manage_permission` check, not re-derived.
    pub is_moderator: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddBoardColumnRequest {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenameBoardColumnRequest {
    pub name: String,
}

/// Replaces a column's settings whole: `None` clears each one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardColumnSettingsRequest {
    pub bound_state: Option<String>,
    #[serde(default)]
    pub wip_limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddBoardCardRequest {
    pub card: CardRefDto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveBoardCardRequest {
    pub to_column_index: usize,
    /// Index in the destination column once the card has left its old
    /// place; past the end (or absent) appends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_position: Option<usize>,
}

/// Answer to a card move or add. `transitioned` is the issue whose state it
/// changed (its card entered a bound column), so the caller can audit that
/// change; it is set even when `ok` is false, because the transition is
/// already stored when the board write loses its race.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveBoardCardResponse {
    pub ok: bool,
    #[serde(default)]
    pub transitioned: Option<TransitionedIssueDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransitionedIssueDto {
    pub number: u64,
    pub state: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum ReorderDirection {
    Up,
    Down,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateMilestoneRequest {
    pub title: String,
    pub description: String,
    pub due_date: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub start_date: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditMilestoneRequest {
    pub title: String,
    pub description: String,
    pub due_date: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub start_date: String,
}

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
    pub title: String,
    pub description: String,
}
