//! Outbound calls to `gitquarry-tracker`'s own loopback API — issue/board/
//! milestone CRUD, replacing what used to be direct in-process
//! `gitquarry_tracker::domain::*` calls before the binary split
//! (`docs/tracker-binary-split-concept.md`). Pulled into one module here
//! since tracker's own surface (issues/board/milestones, ~20 operations) is
//! much bigger than ci's single page. Lives in core so any consumer of
//! tracker over loopback (webui today, the API area and the CLI later) sits
//! on one client, and refusals come back typed.

use crate::app::{AppContext, TrackerLink};
use crate::auth::entities::User;
use crate::migrations::{self, ISSUE_READER_FLOOR, TIME_READER_FLOOR};
use anyhow::{Context, Result, anyhow};
use gitquarry_wire::ipc::SignedRequestBuilderExt;
use gitquarry_wire::tracker::*;
use gitquarry_wire::{PartialListing, Uid, unreadable_in};
use reqwest::Url;
use serde::{Serialize, de::DeserializeOwned};

/// `/_internal/<segments>?uid=<uid>` under `tracker.base_url`. Every segment
/// and query value is percent-encoded on its own, so caller data (a comment
/// id, a status filter) can never add a path segment, a query pair or a
/// fragment and point the call at another repo's `uid`.
///
/// Says nothing of who asks, so only for a call whose answer is the same for
/// everyone; [`endpoint`] is for any other.
fn repo_endpoint(tracker: &TrackerLink, uid: &Uid, segments: &[&str]) -> Result<Url> {
    let mut url = Url::parse(&tracker.base_url)
        .with_context(|| format!("gitquarry-tracker base URL {} isn't a valid URL", tracker.base_url))?;
    url.path_segments_mut()
        .map_err(|()| anyhow!("gitquarry-tracker base URL {} can't carry a path", tracker.base_url))?
        .pop_if_empty()
        .push("_internal")
        .extend(segments);
    url.query_pairs_mut().clear().append_pair("uid", uid.as_str());
    Ok(url)
}

/// [`repo_endpoint`] for a call made for `viewer`, whom tracker answers no more
/// than they may see.
fn endpoint(tracker: &TrackerLink, uid: &Uid, viewer: &Viewer, segments: &[&str]) -> Result<Url> {
    let mut url = repo_endpoint(tracker, uid, segments)?;
    let viewer = serde_json::to_string(viewer).context("encoding who a tracker call is for")?;
    url.query_pairs_mut().append_pair(VIEWER_PARAM, &viewer);
    Ok(url)
}

/// `None` for a 404; the URL comes back for the caller's own errors.
async fn fetch(tracker: &TrackerLink, url: Url) -> Result<Option<(reqwest::Response, Url)>> {
    let resp = tracker
        .http
        .get(url.clone())
        .signed(&tracker.internal_token)
        .send()
        .await
        .with_context(|| format!("couldn't reach gitquarry-tracker at {url}"))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !resp.status().is_success() {
        return Err(failure(resp).await);
    }
    Ok(Some((resp, url)))
}

async fn decode<T: DeserializeOwned>(resp: reqwest::Response, url: &Url) -> Result<T> {
    resp.json()
        .await
        .with_context(|| format!("gitquarry-tracker's response from {url} wasn't valid JSON"))
}

async fn get<T: DeserializeOwned>(tracker: &TrackerLink, url: Url) -> Result<Option<T>> {
    match fetch(tracker, url).await? {
        Some((resp, url)) => decode(resp, &url).await.map(Some),
        None => Ok(None),
    }
}

/// [`get`] for a route every tracker has and that answers an empty value for a
/// repo with nothing in it: a 404 there is a wrong address or a broken
/// tracker, and reading it as "nothing" would hide that.
async fn get_existing<T: DeserializeOwned>(tracker: &TrackerLink, url: Url) -> Result<T> {
    let (resp, url) = require(tracker, url).await?;
    decode(resp, &url).await
}

/// [`get_existing`] for a listing, with how many records tracker left out.
async fn get_listing<T: DeserializeOwned>(tracker: &TrackerLink, url: Url) -> Result<PartialListing<T>> {
    let (resp, url) = require(tracker, url).await?;
    listing(resp, &url).await
}

async fn listing<T: DeserializeOwned>(resp: reqwest::Response, url: &Url) -> Result<PartialListing<T>> {
    let unreadable = unreadable_in(resp.headers());
    Ok(PartialListing {
        items: decode(resp, url).await?,
        unreadable,
    })
}

async fn require(tracker: &TrackerLink, url: Url) -> Result<(reqwest::Response, Url)> {
    fetch(tracker, url.clone())
        .await?
        .ok_or_else(|| anyhow!("gitquarry-tracker returned 404 Not Found for {url}"))
}

async fn post<B: Serialize, T: DeserializeOwned>(tracker: &TrackerLink, url: Url, body: &B) -> Result<T> {
    let resp = tracker
        .http
        .post(url.clone())
        .signed(&tracker.internal_token)
        .json(body)
        .send()
        .await
        .with_context(|| format!("couldn't reach gitquarry-tracker at {url}"))?;
    if !resp.status().is_success() {
        return Err(failure(resp).await);
    }
    resp.json()
        .await
        .with_context(|| format!("gitquarry-tracker's response from {url} wasn't valid JSON"))
}

/// Same as [`post`], but for a route whose success body is empty
/// (`StatusCode::OK` with no JSON), such as deleting a comment.
async fn post_empty<B: Serialize>(tracker: &TrackerLink, url: Url, body: &B) -> Result<()> {
    let resp = tracker
        .http
        .post(url.clone())
        .signed(&tracker.internal_token)
        .json(body)
        .send()
        .await
        .with_context(|| format!("couldn't reach gitquarry-tracker at {url}"))?;
    if !resp.status().is_success() {
        return Err(failure(resp).await);
    }
    Ok(())
}

/// A 4xx from tracker. Only these carry a message written for the person
/// who made the request; a 5xx or a transport failure is turned into a
/// plain error whose text stays in the caller's log.
#[derive(Debug)]
pub struct TrackerRefusal {
    pub status: reqwest::StatusCode,
    pub message: String,
    /// What a caller can act on without parsing `message`; `None` from a
    /// tracker that predates the code or for a refusal that has none.
    pub code: Option<TrackerErrorCode>,
}

impl TrackerRefusal {
    /// The edit carried a version the entity has since moved past, and
    /// nothing was written.
    pub fn is_edit_conflict(&self) -> bool {
        self.code == Some(TrackerErrorCode::EditConflict)
    }

    /// The write would take the repo past a fixed cap, such as its pinned
    /// issues, and nothing was written.
    pub fn is_limit_reached(&self) -> bool {
        self.code == Some(TrackerErrorCode::LimitReached)
    }
}

/// Sends a write that may make an issue confidential or give it a time estimate
/// ([`IssueFieldChange::SetTimeEstimate`]), raising the bucket's reader
/// floor for it if it has to, see [`above_floor`].
///
/// # Errors
///
/// As `send`, or the floor couldn't be raised.
pub async fn admitting_confidential<T, F: Future<Output = Result<T>>>(
    ctx: &AppContext,
    send: impl Fn() -> F,
) -> Result<T> {
    above_floor(ctx, ISSUE_READER_FLOOR, send).await
}

/// Sends a write and, if all that tracker has against it is the bucket's reader
/// floor, raises the floor to `needed` and sends it again. Raising it ends the way
/// back to the releases below it, so a request refused for anything else leaves the
/// floor as it was.
async fn above_floor<T, F: Future<Output = Result<T>>>(
    ctx: &AppContext,
    needed: u32,
    send: impl Fn() -> F,
) -> Result<T> {
    let sent = send().await;
    let needs_floor = |e: &anyhow::Error| {
        e.downcast_ref::<TrackerRefusal>()
            .is_some_and(|refusal| refusal.code == Some(TrackerErrorCode::ReaderFloor))
    };
    if !sent.as_ref().is_err_and(needs_floor) {
        return sent;
    }
    migrations::raise_reader_floor(ctx.backend().as_ref(), &ctx.cipher, needed).await?;
    send().await
}

impl std::fmt::Display for TrackerRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TrackerRefusal {}

async fn failure(resp: reqwest::Response) -> anyhow::Error {
    let status = resp.status();
    let (message, code) = match resp.json::<TrackerErrorBody>().await {
        Ok(body) => (body.error, body.code),
        // A body that isn't tracker's JSON error shape (a proxy's page, a
        // dropped connection) still has a status worth reporting.
        Err(_) => (format!("gitquarry-tracker returned {status}"), None),
    };
    if status.is_client_error() {
        TrackerRefusal { status, message, code }.into()
    } else {
        anyhow!("gitquarry-tracker returned {status}: {message}")
    }
}

/// Whether tracker answers its health route to a call signed as every
/// other one here, so a refused internal token or wire version shows too.
pub async fn health(tracker: &TrackerLink) -> Result<()> {
    let url = format!("{}/_internal/health", tracker.base_url.trim_end_matches('/'));
    let resp = tracker
        .http
        .get(&url)
        .signed(&tracker.internal_token)
        .send()
        .await
        .with_context(|| format!("couldn't reach gitquarry-tracker at {url}"))?;
    if !resp.status().is_success() {
        return Err(failure(resp).await);
    }
    Ok(())
}

// ---- issues ----

/// Every issue set to milestone `number`, open and closed. A tracker that
/// predates the filter answers with every issue of the repo, so check each
/// one's `milestone`. Every `body` comes empty.
pub async fn issues_in_milestone(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
) -> Result<PartialListing<IssueSummary>> {
    let mut url = endpoint(tracker, uid, viewer, &["issues"])?;
    url.query_pairs_mut()
        .append_pair("milestone", &number.to_string())
        .append_pair("brief", "1");
    get_listing(tracker, url).await
}

/// The newest `limit` issues whose number starts with `q` or whose title
/// contains it, ignoring case; an empty `q` matches all. A tracker that
/// predates the filter answers with every issue of the repo, so match and
/// cut the answer again. Already a cut meant for completing a name as it is
/// typed, it doesn't say when an unreadable issue is missing from it. Every
/// `body` comes empty.
pub async fn search_issues(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    q: &str,
    limit: usize,
) -> Result<Vec<IssueSummary>> {
    let mut url = endpoint(tracker, uid, viewer, &["issues"])?;
    url.query_pairs_mut()
        .append_pair("q", q)
        .append_pair("limit", &limit.to_string())
        .append_pair("brief", "1");
    get_existing(tracker, url).await
}

/// One page of the issues `request` matches, with the counts and pins
/// that go around it. A tracker without the route is an error, never an
/// empty page.
pub async fn issue_view(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    request: &IssueViewRequest,
) -> Result<IssueViewPage> {
    let mut url = endpoint(tracker, uid, viewer, &["issues", "view"])?;
    let view = serde_json::to_string(request).context("encoding the issue view request")?;
    url.query_pairs_mut().append_pair("view", &view);
    get_existing(tracker, url).await
}

/// The issues among `numbers` that exist, in one call. Tracker reads each
/// by number, so the cost follows `numbers`, not the size of the repo.
pub async fn issues_by_number(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    numbers: &[u64],
) -> Result<PartialListing<IssueSummary>> {
    get_listing(tracker, numbered(tracker, uid, viewer, numbers)?).await
}

fn numbered(tracker: &TrackerLink, uid: &Uid, viewer: &Viewer, numbers: &[u64]) -> Result<Url> {
    let mut url = endpoint(tracker, uid, viewer, &["issues"])?;
    let joined = numbers.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    url.query_pairs_mut().append_pair("numbers", &joined);
    Ok(url)
}

/// Which of `numbers`, at most 200, are issues of the repo; a damaged one isn't
/// counted among them.
pub async fn existing_issues(tracker: &TrackerLink, uid: &Uid, viewer: &Viewer, numbers: &[u64]) -> Result<Vec<u64>> {
    let found = brief_issues(tracker, uid, viewer, numbers).await?;
    Ok(found.into_iter().map(|issue| issue.number).collect())
}

/// As [`existing_issues`], each issue whole but for its `body`, which comes empty.
pub(crate) async fn brief_issues(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    numbers: &[u64],
) -> Result<Vec<IssueSummary>> {
    let mut url = numbered(tracker, uid, viewer, numbers)?;
    url.query_pairs_mut().append_pair("brief", "1");
    get_existing(tracker, url).await
}

/// Every workflow state id some issue on `uid` is in, open or closed. Takes no
/// viewer and names no issue: it decides whether a state can be deleted, which
/// must count an issue whoever deletes it can't see.
pub async fn issue_state_ids(tracker: &TrackerLink, uid: &Uid) -> Result<Vec<String>> {
    get_existing(tracker, repo_endpoint(tracker, uid, &["issues", "state-ids"])?).await
}

/// Every priority and kind id some issue on `uid` holds, open or closed, whoever
/// asks, as [`issue_state_ids`].
pub async fn issue_field_ids(tracker: &TrackerLink, uid: &Uid) -> Result<IssueFieldIdsInUse> {
    get_existing(tracker, repo_endpoint(tracker, uid, &["issues", "field-ids"])?).await
}

pub async fn get_issue(tracker: &TrackerLink, uid: &Uid, viewer: &Viewer, number: u64) -> Result<Option<IssueSummary>> {
    get(
        tracker,
        endpoint(tracker, uid, viewer, &["issues", &number.to_string()])?,
    )
    .await
}

/// `None` if `number` doesn't exist.
pub async fn issue_relations(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
) -> Result<Option<IssueRelationsDto>> {
    get(
        tracker,
        endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "relations"])?,
    )
    .await
}

/// Issues of the repo mentioning merge request `number` as `!N`.
pub async fn merge_request_mentions(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
) -> Result<MergeRequestMentionsDto> {
    get_existing(
        tracker,
        endpoint(
            tracker,
            uid,
            viewer,
            &["merge-requests", &number.to_string(), "mentions"],
        )?,
    )
    .await
}

/// The issues linked to merge request `number` and those its text closes;
/// `None` if the repo has no such merge request.
pub async fn merge_request_issues(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
) -> Result<Option<MergeRequestIssuesDto>> {
    get(
        tracker,
        endpoint(tracker, uid, viewer, &["merge-requests", &number.to_string(), "issues"])?,
    )
    .await
}

/// The issues of merge request `number` afterwards. Tracker checks neither who
/// `edit.actor` is nor whether the merge request may still change.
pub async fn edit_merge_request_issues(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    edit: &EditMergeRequestIssuesRequest,
) -> Result<MergeRequestIssuesDto> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["merge-requests", &number.to_string(), "issues"])?,
        edit,
    )
    .await
}

/// The merge requests linked to issue `number`; `None` if it doesn't exist.
pub async fn linked_merge_requests(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
) -> Result<Option<Vec<IssueMergeRequestDto>>> {
    get(
        tracker,
        endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "merge-requests"])?,
    )
    .await
}

pub async fn create_issue(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    req: &CreateIssueRequest,
) -> Result<IssueSummary> {
    post(tracker, endpoint(tracker, uid, viewer, &["issues"])?, req).await
}

pub async fn edit_issue(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    req: &EditIssueRequest,
) -> Result<bool> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "edit"])?,
        req,
    )
    .await
}

/// `Ok(false)` if the issue changed under the write and nothing was written.
pub async fn change_issue(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    change: &IssueChangeRequest,
) -> Result<bool> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "change"])?,
        change,
    )
    .await
}

pub async fn edit_issue_relations(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    edit: &EditIssueRelationsRequest,
) -> Result<bool> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "relations"])?,
        edit,
    )
    .await
}

/// `None` if `number` doesn't exist.
pub async fn related_issues(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
) -> Result<Option<RelatedIssuesDto>> {
    get(
        tracker,
        endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "related"])?,
    )
    .await
}

/// The issues related to `number` afterwards.
pub async fn edit_related_issues(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    edit: &EditRelatedIssuesRequest,
) -> Result<RelatedIssuesDto> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "related"])?,
        edit,
    )
    .await
}

pub async fn close_issue(tracker: &TrackerLink, uid: &Uid, viewer: &Viewer, number: u64, actor: &str) -> Result<bool> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "close"])?,
        &CloseIssueRequest {
            actor: actor.to_string(),
        },
    )
    .await
}

pub async fn reopen_issue(tracker: &TrackerLink, uid: &Uid, viewer: &Viewer, number: u64, actor: &str) -> Result<bool> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "reopen"])?,
        &ReopenIssueRequest {
            actor: actor.to_string(),
        },
    )
    .await
}

pub async fn transition_issue(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    actor: &str,
    state: &str,
) -> Result<bool> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "transition"])?,
        &TransitionIssueRequest {
            actor: actor.to_string(),
            state: state.to_string(),
        },
    )
    .await
}

/// Locks, unlocks, pins or unpins `number`. `Ok(false)` means the issue
/// changed under the write and nothing was written.
pub async fn set_issue_flag(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    req: &IssueFlagRequest,
) -> Result<bool> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "flag"])?,
        req,
    )
    .await
}

pub async fn list_issue_comments(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
) -> Result<Option<PartialListing<IssueCommentDto>>> {
    let url = endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "comments"])?;
    match fetch(tracker, url).await? {
        Some((resp, url)) => listing(resp, &url).await.map(Some),
        None => Ok(None),
    }
}

/// Oldest first, capped by the tracker; [`IssueEventsDto::partial`] says
/// older ones were left out and [`IssueEventsDto::unreadable`] how many
/// damaged ones were. `None` as in [`list_issue_comments`].
pub async fn list_issue_events(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    reader: &TimeQuery,
) -> Result<Option<IssueEventsDto>> {
    let url = endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "events"])?;
    get(tracker, read_by(url, reader)?).await
}

/// `is_moderator` is whether `actor` is `Developer` or above on the repo,
/// which a locked issue requires. Gives the comment as stored; its version is
/// `None` when the tracker couldn't read it back.
pub async fn add_issue_comment(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    actor: &User,
    body: &str,
    is_moderator: bool,
) -> Result<IssueCommentDto> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "comments"])?,
        &AddIssueCommentRequest {
            actor: actor.username.clone(),
            actor_uid: Some(actor.uid.clone()),
            body: body.to_string(),
            is_moderator,
        },
    )
    .await
}

pub async fn edit_issue_comment(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    comment_id: &str,
    req: &EditIssueCommentRequest,
) -> Result<bool> {
    post(
        tracker,
        endpoint(
            tracker,
            uid,
            viewer,
            &["issues", &number.to_string(), "comments", comment_id, "edit"],
        )?,
        req,
    )
    .await
}

pub async fn delete_issue_comment(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    comment_id: &str,
    actor: &User,
    is_moderator: bool,
) -> Result<()> {
    post_empty(
        tracker,
        endpoint(
            tracker,
            uid,
            viewer,
            &["issues", &number.to_string(), "comments", comment_id, "delete"],
        )?,
        &DeleteIssueCommentRequest {
            actor: actor.username.clone(),
            actor_uid: Some(actor.uid.clone()),
            is_moderator,
        },
    )
    .await
}

// ---- questions ----

/// The questions on `number`, oldest first; `None` as in
/// [`list_issue_comments`].
pub async fn issue_questions(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    query: &QuestionsQuery,
) -> Result<Option<PartialListing<QuestionDto>>> {
    let url = questions_url(
        tracker,
        uid,
        viewer,
        &["issues", &number.to_string(), "questions"],
        query,
    )?;
    match fetch(tracker, url).await? {
        Some((resp, url)) => listing(resp, &url).await.map(Some),
        None => Ok(None),
    }
}

/// One page of the questions of the whole repo that `query` narrows down to, newest
/// first, without those on an issue that `viewer` may not see. Tracker reads a
/// bounded number of them, so a page may come short of its limit and have a next
/// one.
pub async fn repo_questions(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    query: &QuestionsQuery,
) -> Result<QuestionPageDto> {
    get_existing(tracker, questions_url(tracker, uid, viewer, &["questions"], query)?).await
}

fn questions_url(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    segments: &[&str],
    query: &QuestionsQuery,
) -> Result<Url> {
    let mut url = endpoint(tracker, uid, viewer, segments)?;
    let query = serde_json::to_string(query).context("encoding which questions a tracker call is for")?;
    url.query_pairs_mut().append_pair(QUESTIONS_PARAM, &query);
    Ok(url)
}

/// The first question stored raises the bucket's reader floor, for good: 0.8.0 can't
/// open it from then on. A refused one or a dry run doesn't, see [`above_floor`].
pub async fn ask_question(
    ctx: &AppContext,
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    req: &AskQuestionRequest,
) -> Result<QuestionDto> {
    let url = endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "questions"])?;
    let send = || post(tracker, url.clone(), req);
    above_floor(ctx, migrations::QUESTION_READER_FLOOR, send).await
}

pub async fn answer_question(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    (number, id): (u64, &str),
    req: &AnswerQuestionRequest,
) -> Result<QuestionDto> {
    let number = number.to_string();
    let url = endpoint(tracker, uid, viewer, &["issues", &number, "questions", id, "answer"])?;
    post(tracker, url, req).await
}

pub async fn withdraw_question(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    (number, id): (u64, &str),
    req: &WithdrawQuestionRequest,
) -> Result<QuestionDto> {
    let number = number.to_string();
    let url = endpoint(tracker, uid, viewer, &["issues", &number, "questions", id, "withdraw"])?;
    post(tracker, url, req).await
}

pub async fn reassign_question(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    (number, id): (u64, &str),
    req: &ReassignQuestionRequest,
) -> Result<QuestionDto> {
    let number = number.to_string();
    let url = endpoint(tracker, uid, viewer, &["issues", &number, "questions", id, "reassign"])?;
    post(tracker, url, req).await
}

// ---- time ----

/// What is logged on `number`, with the entries that `reader` may read; `None` as in
/// [`list_issue_comments`].
pub async fn issue_time(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    reader: &TimeQuery,
) -> Result<Option<IssueTimeDto>> {
    let url = endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "time"])?;
    get(tracker, read_by(url, reader)?).await
}

fn read_by(mut url: Url, reader: &TimeQuery) -> Result<Url> {
    let reader = serde_json::to_string(reader).context("encoding who reads the time of an issue")?;
    url.query_pairs_mut().append_pair(TIME_PARAM, &reader);
    Ok(url)
}

/// Raises the bucket's reader floor with the first entry stored, as [`ask_question`]
/// does with the first question.
pub async fn log_time(
    ctx: &AppContext,
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    req: &LogTimeRequest,
) -> Result<TimeEntryDto> {
    let url = endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "time"])?;
    let send = || post(tracker, url.clone(), req);
    above_floor(ctx, TIME_READER_FLOOR, send).await
}

pub async fn edit_time(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    (number, id): (u64, &str),
    req: &EditTimeRequest,
) -> Result<TimeEntryDto> {
    let number = number.to_string();
    let url = endpoint(tracker, uid, viewer, &["issues", &number, "time", id, "edit"])?;
    post(tracker, url, req).await
}

/// Gives the entry as it was. Whoever calls it has to record it in the audit log:
/// a moderator may delete what somebody else logged.
pub async fn delete_time(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    (number, id): (u64, &str),
    req: &DeleteTimeRequest,
) -> Result<TimeEntryDto> {
    let number = number.to_string();
    let url = endpoint(tracker, uid, viewer, &["issues", &number, "time", id, "delete"])?;
    post(tracker, url, req).await
}

/// What the account `account` chose to be told of issue `number`. Apart from `viewer`,
/// as in [`SetSubscriptionRequest`].
pub async fn subscription(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    account: &Uid,
) -> Result<Option<SubscriptionDto>> {
    let mut url = endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "subscription"])?;
    url.query_pairs_mut().append_pair(ACCOUNT_PARAM, account.as_str());
    get(tracker, url).await
}

pub async fn set_subscription(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    req: &SetSubscriptionRequest,
) -> Result<SubscriptionDto> {
    let url = endpoint(tracker, uid, viewer, &["issues", &number.to_string(), "subscription"])?;
    post(tracker, url, req).await
}

// ---- board ----

pub async fn get_board(tracker: &TrackerLink, uid: &Uid, viewer: &Viewer) -> Result<BoardStateDto> {
    get_existing(tracker, endpoint(tracker, uid, viewer, &["board"])?).await
}

pub async fn add_board_column(tracker: &TrackerLink, uid: &Uid, viewer: &Viewer, name: &str) -> Result<bool> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["board", "columns"])?,
        &AddBoardColumnRequest { name: name.to_string() },
    )
    .await
}

/// Makes `columns` the board's columns in one write, if it still has `expected`.
pub async fn replace_board_columns(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    expected: Vec<BoardColumnFields>,
    columns: Vec<PlacedBoardColumn>,
) -> Result<bool> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["board", "columns", "replace"])?,
        &ReplaceBoardColumnsRequest { expected, columns },
    )
    .await
}

pub async fn rename_board_column(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    column_index: usize,
    name: &str,
) -> Result<bool> {
    post(
        tracker,
        endpoint(
            tracker,
            uid,
            viewer,
            &["board", "columns", &column_index.to_string(), "rename"],
        )?,
        &RenameBoardColumnRequest { name: name.to_string() },
    )
    .await
}

pub async fn reorder_board_column(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    column_index: usize,
    direction: ReorderDirection,
) -> Result<bool> {
    post(
        tracker,
        endpoint(
            tracker,
            uid,
            viewer,
            &["board", "columns", &column_index.to_string(), "reorder"],
        )?,
        &direction,
    )
    .await
}

pub async fn set_board_column_settings(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    column_index: usize,
    bound_state: Option<&str>,
    wip_limit: Option<u32>,
) -> Result<bool> {
    post(
        tracker,
        endpoint(
            tracker,
            uid,
            viewer,
            &["board", "columns", &column_index.to_string(), "settings"],
        )?,
        &BoardColumnSettingsRequest {
            bound_state: bound_state.map(str::to_string),
            wip_limit,
        },
    )
    .await
}

pub async fn remove_board_column(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    column_index: usize,
) -> Result<bool> {
    post(
        tracker,
        endpoint(
            tracker,
            uid,
            viewer,
            &["board", "columns", &column_index.to_string(), "remove"],
        )?,
        &(),
    )
    .await
}

pub async fn add_board_card(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    column_index: usize,
    actor: &str,
    card: CardRefDto,
) -> Result<MoveBoardCardResponse> {
    post(
        tracker,
        endpoint(
            tracker,
            uid,
            viewer,
            &["board", "columns", &column_index.to_string(), "cards"],
        )?,
        &AddBoardCardRequest {
            actor: actor.to_string(),
            card,
        },
    )
    .await
}

pub async fn move_board_card(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    card_id: u64,
    actor: &str,
    to_column_index: usize,
    to_position: Option<usize>,
) -> Result<MoveBoardCardResponse> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["board", "cards", &card_id.to_string(), "move"])?,
        &MoveBoardCardRequest {
            actor: actor.to_string(),
            to_column_index,
            to_position,
        },
    )
    .await
}

pub async fn reorder_board_card(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    card_id: u64,
    direction: ReorderDirection,
) -> Result<bool> {
    post(
        tracker,
        endpoint(
            tracker,
            uid,
            viewer,
            &["board", "cards", &card_id.to_string(), "reorder"],
        )?,
        &direction,
    )
    .await
}

pub async fn remove_board_card(tracker: &TrackerLink, uid: &Uid, viewer: &Viewer, card_id: u64) -> Result<bool> {
    post(
        tracker,
        endpoint(
            tracker,
            uid,
            viewer,
            &["board", "cards", &card_id.to_string(), "remove"],
        )?,
        &(),
    )
    .await
}

// ---- milestones ----

pub async fn list_milestones(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
) -> Result<PartialListing<MilestoneSummaryDto>> {
    get_listing(tracker, endpoint(tracker, uid, viewer, &["milestones"])?).await
}

/// [`list_milestones`] with the issue counters recomputed from the issues that
/// `viewer` may see: the stored ones only count the public ones. That can make
/// tracker read every issue of the repo, so only what shows the counters asks for
/// it, not every view that just needs the titles.
pub async fn list_milestones_reconciled(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
) -> Result<PartialListing<MilestoneSummaryDto>> {
    let mut url = endpoint(tracker, uid, viewer, &["milestones"])?;
    url.query_pairs_mut().append_pair("reconcile", "1");
    get_listing(tracker, url).await
}

pub async fn get_milestone(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
) -> Result<Option<MilestoneSummaryDto>> {
    get(
        tracker,
        endpoint(tracker, uid, viewer, &["milestones", &number.to_string()])?,
    )
    .await
}

/// [`get_milestone`] with its counters as in [`list_milestones_reconciled`].
pub async fn get_milestone_reconciled(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
) -> Result<Option<MilestoneSummaryDto>> {
    let mut url = endpoint(tracker, uid, viewer, &["milestones", &number.to_string()])?;
    url.query_pairs_mut().append_pair("reconcile", "1");
    get(tracker, url).await
}

/// [`list_milestones_reconciled`] with [`MilestoneSummaryDto::time`]. Tracker reads
/// every entry logged on the issues of every milestone for it, unless it did a moment
/// ago, so only what shows the totals asks for it.
pub async fn list_milestones_with_time(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
) -> Result<PartialListing<MilestoneSummaryDto>> {
    get_listing(tracker, with_totals(endpoint(tracker, uid, viewer, &["milestones"])?)).await
}

/// [`get_milestone_reconciled`] with its time, as in [`list_milestones_with_time`].
pub async fn get_milestone_with_time(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
) -> Result<Option<MilestoneSummaryDto>> {
    let url = endpoint(tracker, uid, viewer, &["milestones", &number.to_string()])?;
    get(tracker, with_totals(url)).await
}

fn with_totals(mut url: Url) -> Url {
    url.query_pairs_mut()
        .append_pair("reconcile", "1")
        .append_pair(MILESTONE_TIME_PARAM, "1");
    url
}

pub async fn create_milestone(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    title: &str,
    description: &str,
    due_date: &str,
    start_date: &str,
) -> Result<MilestoneSummaryDto> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["milestones"])?,
        &CreateMilestoneRequest {
            title: title.to_string(),
            description: description.to_string(),
            due_date: due_date.to_string(),
            start_date: start_date.to_string(),
        },
    )
    .await
}

pub async fn edit_milestone(
    tracker: &TrackerLink,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
    req: &EditMilestoneRequest,
) -> Result<bool> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["milestones", &number.to_string(), "edit"])?,
        req,
    )
    .await
}

pub async fn close_milestone(tracker: &TrackerLink, uid: &Uid, viewer: &Viewer, number: u64) -> Result<bool> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["milestones", &number.to_string(), "close"])?,
        &(),
    )
    .await
}

pub async fn reopen_milestone(tracker: &TrackerLink, uid: &Uid, viewer: &Viewer, number: u64) -> Result<bool> {
    post(
        tracker,
        endpoint(tracker, uid, viewer, &["milestones", &number.to_string(), "reopen"])?,
        &(),
    )
    .await
}
