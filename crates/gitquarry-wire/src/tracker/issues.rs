/// One repo label with its colour, as core's `GET /_internal/repos/labels`
/// lists it next to the bare names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoLabelColor {
    pub name: String,
    pub color: String,
}

/// Most labels on one issue. Every label renders on the issue page, and past a
/// few dozen on one issue they stop sorting anything.
pub const MAX_ISSUE_LABELS: usize = 32;

/// Most assignees of one issue. Each costs the tracker a round trip to core
/// before anything is written, so the cap also bounds how many calls one edit
/// can make.
pub const MAX_ISSUE_ASSIGNEES: usize = 16;

/// Most story points an issue can be estimated at.
pub const MAX_ISSUE_ESTIMATE: u32 = 1000;

/// How far any walk up an issue's chain of parents goes, and so how deep a
/// parent may already sit when an issue is put under it.
pub const MAX_ISSUE_PARENT_DEPTH: usize = 32;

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
    /// The account behind `author`; `None` on an issue filed before it was stored.
    /// For [`Self::signature`], never for an answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_uid: Option<Uid>,
    #[serde(default)]
    pub assignees: Vec<String>,
    /// As [`Self::author_uid`], for each of [`Self::assignees`] whose account is
    /// known. For [`Self::participants`], never for an answer.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub assignee_uids: BTreeMap<String, Uid>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub milestone: Option<u64>,
    /// As stored on this issue alone: `blocks`/`blocked_by` may lack the
    /// half of a pair whose mirror write never landed, or that only a
    /// confidential issue stores. What a page displays
    /// is [`IssueRelationsDto`], which reads both sides. None names an issue
    /// that the viewer may not see.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate: Option<u32>,
    /// Minutes the work is expected to take, at most
    /// [`super::MAX_ISSUE_TIME_ESTIMATE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_estimate: Option<u32>,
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
    /// Why the issue is closed; `None` while open and on an issue closed
    /// before reasons were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_reason: Option<CloseReasonDto>,
    /// Below `Developer`, no one may comment or edit a comment while set.
    /// An older tracker never sends it, which reads as unlocked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locked: bool,
    /// Listed first on the issue list while open; at most three per repo.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// Shown to `Developer` and above on the repo, its author and its assignees
    /// alone, so this is only ever sent to one of them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confidential: bool,
    /// Opaque token of what this summary says of the issue to its viewer; an
    /// edit form sends it back as [`EditIssueRequest::expected_version`]. That of a
    /// confidential issue also covers its comments, questions and events for a viewer
    /// who may make it public: see [`version_without_thread`].
    /// Only the single-issue read fills it, and an older tracker never does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Apart from the digests at either side of it.
const THREAD_VERSION_SEPARATOR: char = '.';

/// An [`IssueSummary::version`] that covers the issue's thread too.
pub fn version_with_thread(issue: &str, thread: &str) -> String {
    format!("{issue}{THREAD_VERSION_SEPARATOR}{thread}")
}

/// What an [`IssueSummary::version`] says of the issue alone, which is all that
/// any edit but making it public is held to: a comment added since doesn't refuse
/// a new title.
pub fn version_without_thread(version: &str) -> &str {
    version
        .split_once(THREAD_VERSION_SEPARATOR)
        .map_or(version, |(issue, _thread)| issue)
}

/// What an [`IssueViewRequest`] asks of a value an issue may not have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueValueFilter<T> {
    Unset,
    Is(T),
}

/// The order of an [`IssueViewRequest`]. Ties keep newest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueViewSort {
    #[default]
    Newest,
    Oldest,
    /// Latest `updated_at` first.
    Updated,
    /// Priority ids, highest first; unset and unlisted ones go last.
    Priority(Vec<String>),
}

/// `GET /_internal/issues/view?view=<json>` (core and webui → tracker): one page of
/// the filtered listing, so the rest of the repo's issues stay in tracker.
/// Every filter set must match.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IssueViewRequest {
    /// `None` lists open and closed alike; the counts ignore it.
    pub status: Option<IssueStatus>,
    /// Set for a query the page refused: nothing matches, pins still come.
    pub matches_nothing: bool,
    pub labels: Vec<String>,
    pub no_label: bool,
    pub assignee: Option<IssueValueFilter<String>>,
    /// Any of these numbers.
    pub milestone: Option<IssueValueFilter<Vec<u64>>>,
    pub author: Option<String>,
    /// Keeps only these numbers, among those the viewer may see.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub numbers: Option<Vec<u64>>,
    /// Keeps the confidential ones among those the viewer may see.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confidential: bool,
    pub priority: Option<IssueValueFilter<String>>,
    pub kind: Option<IssueValueFilter<String>>,
    /// Words the title or body must contain, ignoring ASCII case.
    pub text: Vec<String>,
    pub sort: IssueViewSort,
    /// 1-based; a page past the last one reads as the last one.
    pub page: usize,
    pub page_size: usize,
    /// Starts the answer after this many matches, whatever `page` says, for a
    /// listing whose page size may change from one page to the next. Past the
    /// last match the answer has no issues.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct IssueViewPage {
    /// Matches by status, whichever one the request lists.
    pub open: usize,
    pub closed: usize,
    /// The page served; means nothing under [`IssueViewRequest::offset`].
    pub page: usize,
    /// The rows of that page, the only ones sent with their bodies.
    pub issues: Vec<IssueSummary>,
    /// The repo's open pinned issues, whatever the filters.
    pub pinned: Vec<IssueRefDto>,
    /// As [`crate::PartialListing::unreadable`].
    #[serde(default)]
    pub unreadable: usize,
}

/// Variants are only ever added; one this build doesn't know reads as
/// [`Self::Unknown`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CloseReasonDto {
    /// Closed by a user: the close action, a transition or a board move.
    Manual,
    /// Closed by merging merge request `number`.
    MergeRequest { number: u64 },
    #[serde(other)]
    Unknown,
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
    /// As [`IssueSummary::kind`]. An older tracker never sends it, which reads
    /// as unset and so as fitting anywhere in the hierarchy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Only in [`IssueRelationsDto::children`]; an older tracker never sends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child: Option<IssueChildDto>,
    /// As [`IssueSummary::confidential`]. An older tracker never sends it,
    /// which reads as not confidential.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confidential: bool,
}

/// What the subtask list of an issue page shows of a child besides its link.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct IssueChildDto {
    #[serde(default)]
    pub assignees: Vec<String>,
    #[serde(default)]
    pub estimate: Option<u32>,
    /// `None` when the issue has too many children to look around each one:
    /// nothing is known then, rather than that nothing is there.
    #[serde(default)]
    pub around: Option<IssueChildAroundDto>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct IssueChildAroundDto {
    /// An issue still open blocks it.
    #[serde(default)]
    pub blocked: bool,
    /// Its own direct children that are closed, out of `total`.
    #[serde(default)]
    pub closed: usize,
    #[serde(default)]
    pub total: usize,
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
    #[serde(default)]
    pub related: Vec<IssueRefDto>,
    /// Related issues missing from `related` because they are damaged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_unreadable: Vec<u64>,
    /// Issues whose body mentions this issue's `#N`.
    #[serde(default)]
    pub mentioned_in: IssueRefsDto,
    /// Damaged issues that may belong in any of these lists, as
    /// [`crate::PartialListing::unreadable`].
    #[serde(default)]
    pub unreadable: usize,
}

/// The issues whose body mentions a merge request's `!N`.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct MergeRequestMentionsDto {
    #[serde(default)]
    pub mentioned_in: IssueRefsDto,
    /// As [`IssueRelationsDto::unreadable`].
    #[serde(default)]
    pub unreadable: usize,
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
    /// As [`IssueSummary::author_uid`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_uid: Option<Uid>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: String,
    /// As [`IssueSummary::version`], sent back as
    /// [`EditIssueCommentRequest::expected_version`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

impl IssueSummary {
    /// Its author and assignees, as signed: what [`Signature::is_of`] takes to
    /// say whether an account takes part.
    pub fn participants(&self) -> impl Iterator<Item = Signature<'_>> {
        let assignees = self.assignees.iter().map(|username| Signature {
            username,
            uid: self.assignee_uids.get(username),
            at: &self.created_at,
        });
        std::iter::once(self.signature()).chain(assignees)
    }

    pub fn signature(&self) -> Signature<'_> {
        Signature {
            username: &self.author,
            uid: self.author_uid.as_ref(),
            at: &self.created_at,
        }
    }
}

impl IssueCommentDto {
    pub fn signature(&self) -> Signature<'_> {
        Signature {
            username: &self.author,
            uid: self.author_uid.as_ref(),
            at: &self.created_at,
        }
    }
}

/// Everything an issue is filed with, in one write: all of it is accepted or
/// nothing is filed.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct CreateIssueRequest {
    pub title: String,
    pub body: String,
    pub actor: String,
    /// The account of `actor`, stored as the author's. Not taken from the viewer:
    /// that of a token without the permission for confidential issues names nobody.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_uid: Option<Uid>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignees: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub milestone: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate: Option<u32>,
    /// Filed as confidential, by whoever the request's viewer names. Refused
    /// with [`super::TrackerErrorCode::ReaderFloor`] while the bucket isn't ready
    /// for one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confidential: bool,
}

/// `POST /_internal/issues/{number}/close`: the same already-decided
/// identity `webui` resolves for every other write, recorded on the issue
/// as who closed it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloseIssueRequest {
    pub actor: String,
}

/// Replaces every field it carries; `None` clears `milestone`, `priority`
/// and `kind`. `parent`, `time_estimate` and `confidential` are left as stored when
/// absent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditIssueRequest {
    pub actor: String,
    pub title: String,
    pub body: String,
    pub labels_csv: String,
    pub assignees_csv: String,
    pub milestone: Option<u64>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    /// `None` keeps the parent, which is what a caller that predates the
    /// field, or has no control for it, means.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ParentChange>,
    /// As [`IssueFieldChange::SetTimeEstimate`], in the same write as the rest;
    /// `None` leaves it as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_estimate: Option<TimeEstimateChange>,
    /// As [`IssueFieldChange::SetConfidential`], in the same write as the rest;
    /// `None` leaves it as it is. `false` takes [`Self::expected_version`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidential: Option<bool>,
    /// The [`IssueSummary::version`] the edit was made against: tracker
    /// refuses it with [`super::TrackerErrorCode::EditConflict`] if the issue has
    /// changed since. `None` writes over whatever is stored, which is what
    /// a caller that predates versions gets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<String>,
}

/// What an edit does to an issue's time estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeEstimateChange {
    Clear,
    /// Minutes, from 1 to [`super::MAX_ISSUE_TIME_ESTIMATE`].
    Set(u32),
}

impl TimeEstimateChange {
    /// The estimate the issue ends up with.
    pub fn minutes(self) -> Option<u32> {
        match self {
            TimeEstimateChange::Clear => None,
            TimeEstimateChange::Set(minutes) => Some(minutes),
        }
    }
}

/// What an edit does to an issue's parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParentChange {
    Clear,
    Set(u64),
}

impl ParentChange {
    /// The parent the issue ends up with.
    pub fn parent(self) -> Option<u64> {
        match self {
            ParentChange::Clear => None,
            ParentChange::Set(number) => Some(number),
        }
    }
}

/// One field of an issue changed on its own
/// (`POST /_internal/issues/{number}/change`): what a bulk action on the
/// issue list applies to each selected issue. Tracker reads and writes the
/// issue under one CAS, leaving every other field as stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssueChangeRequest {
    pub actor: String,
    pub change: IssueFieldChange,
    /// The [`IssueSummary::version`] of what `actor` agreed to publish. Only looked at
    /// to take the mark off a confidential issue, which is refused without it, and
    /// with [`super::TrackerErrorCode::EditConflict`] if the issue or its thread
    /// changed since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", content = "value", rename_all = "snake_case")]
pub enum IssueFieldChange {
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
    /// In minutes; `None` clears it. Setting one may be refused with
    /// [`super::TrackerErrorCode::ReaderFloor`] while the bucket isn't ready for it.
    SetTimeEstimate(Option<u32>),
    /// `None` leaves the issue without a parent.
    SetParent(Option<u64>),
    /// Only from a viewer who sees every confidential issue of the repo.
    /// Marking one may be refused as [`CreateIssueRequest::confidential`] is.
    SetConfidential(bool),
}

/// Replaces an issue's parent, dependencies and estimate whole: an empty
/// list or `None` clears that field.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditIssueRelationsRequest {
    pub actor: String,
    #[serde(default)]
    pub parent: Option<u64>,
    #[serde(default)]
    pub blocks: Vec<u64>,
    #[serde(default)]
    pub blocked_by: Vec<u64>,
    #[serde(default)]
    pub estimate: Option<u32>,
    /// Whether `actor` is `Developer` or above on the repo, resolved by the
    /// caller. Without it the edit may only rewrite the other side of a
    /// dependency on an unlocked issue `actor` opened. Absent reads as
    /// `false`, so an older caller gets the narrower rule.
    #[serde(default)]
    pub is_moderator: bool,
}

/// Relates an issue to others and takes such links away; the ones it names in
/// neither list stay. Naming one that is already so changes nothing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditRelatedIssuesRequest {
    pub actor: String,
    #[serde(default)]
    pub add: Vec<u64>,
    #[serde(default)]
    pub remove: Vec<u64>,
    /// As [`EditIssueRelationsRequest::is_moderator`], here for both issues of
    /// each link.
    #[serde(default)]
    pub is_moderator: bool,
    /// Checks and answers as the edit would, and writes nothing.
    #[serde(default)]
    pub dry_run: bool,
}

/// The issues related to one, lowest number first.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct RelatedIssuesDto {
    #[serde(default)]
    pub issues: Vec<IssueRefDto>,
    /// Related issues missing from `issues` because they can't be parsed.
    #[serde(default)]
    pub unreadable: usize,
}

/// An issue that merging a merge request bears on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeRequestIssueDto {
    /// With its [`IssueRefDto::child`], which tells what is around it.
    pub issue: IssueRefDto,
    /// Linked by hand, whatever the merge request's text says.
    pub linked: bool,
    /// The merge request's text says `closes #N`.
    pub by_keyword: bool,
    /// Whether a merge into a branch that closes issues closes it: what the
    /// link says or, without one, the text.
    pub closes: bool,
}

/// The issues linked to a merge request and those its text closes, lowest
/// number first.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct MergeRequestIssuesDto {
    #[serde(default)]
    pub issues: Vec<MergeRequestIssueDto>,
    /// The text closes more issues than are listed here.
    #[serde(default)]
    pub partial: bool,
    /// Issues missing from `issues` because they can't be parsed.
    #[serde(default)]
    pub unreadable: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkIssueDto {
    pub number: u64,
    /// `None` keeps what the link says; on a new one, closes an issue that the
    /// text closes already or whose kind [`super::kind_closes_on_merge`].
    #[serde(default)]
    pub closes: Option<bool>,
}

/// Links issues to a merge request and takes such links away; the ones it
/// names in neither list stay. The caller has checked that `actor` may edit
/// the merge request and that it isn't merged.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditMergeRequestIssuesRequest {
    pub actor: String,
    #[serde(default)]
    pub add: Vec<LinkIssueDto>,
    #[serde(default)]
    pub remove: Vec<u64>,
    /// Checks and answers as the edit would, and writes nothing.
    #[serde(default)]
    pub dry_run: bool,
}

/// A merge request linked to an issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueMergeRequestDto {
    pub number: u64,
    pub closes: bool,
}

/// Who moved the issue is recorded as who closed it when `state` is
/// terminal.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransitionIssueRequest {
    pub actor: String,
    pub state: String,
}

/// `POST /_internal/issues/{number}/reopen`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReopenIssueRequest {
    pub actor: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddIssueCommentRequest {
    pub actor: String,
    /// As [`CreateIssueRequest::actor_uid`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_uid: Option<Uid>,
    pub body: String,
    /// Whether `actor` is `Developer` or above on the repo, which a locked
    /// issue requires; resolved by the caller, as
    /// [`DeleteIssueCommentRequest::is_moderator`]. Absent reads as `false`,
    /// so an older caller can't comment on a locked issue.
    #[serde(default)]
    pub is_moderator: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditIssueCommentRequest {
    pub actor: String,
    /// The account of `actor`; without it they are nobody's author.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_uid: Option<Uid>,
    pub body: String,
    /// As [`EditIssueRequest::expected_version`], against
    /// [`IssueCommentDto::version`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<String>,
    /// As [`AddIssueCommentRequest::is_moderator`]: on a locked issue only
    /// such an author may still edit their own comment.
    #[serde(default)]
    pub is_moderator: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteIssueCommentRequest {
    pub actor: String,
    /// As [`EditIssueCommentRequest::actor_uid`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_uid: Option<Uid>,
    /// Same "caller already resolved this" posture every field here has —
    /// `webui`'s own `require_manage_permission` check, not re-derived.
    pub is_moderator: bool,
}

/// The most issues of one repo tracker lets be pinned at once, open or
/// closed, so the issue list never has more to show first.
pub const MAX_PINNED_ISSUES: usize = 3;

/// Which flag [`IssueFlagRequest`] sets or clears.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueFlagDto {
    /// Only `Developer` and above may comment while set.
    Locked,
    /// Listed first on the issue list; at most three per repo.
    Pinned,
}

/// `POST /_internal/issues/{number}/flag`: lock, unlock, pin or unpin.
/// Tracker refuses it unless `is_moderator`, and refuses a pin past the cap
/// with [`super::TrackerErrorCode::LimitReached`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssueFlagRequest {
    pub actor: String,
    /// Whether `actor` is `Developer` or above on the repo, resolved by the
    /// caller.
    pub is_moderator: bool,
    pub flag: IssueFlagDto,
    pub enabled: bool,
    /// As [`EditIssueRequest::expected_version`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<String>,
}

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use super::workflow::IssueChoice;
use crate::Uid;
use crate::authorship::Signature;
