//! Issue metadata — same `s3db` [`Collection`] convention as
//! `gitquarry_core::storage::pull_requests` (see that module's own doc
//! comment for why: metadata like `RepoConfig`, scoped per-repo-uid at
//! runtime, so `#[derive(Entity)]`'s compile-time-literal collection name
//! can't be used and `Collection::new_owned` is the escape hatch instead).
//!
//! Unlike pull requests, issues never cross the core/federation IPC
//! boundary in this version — no `gitquarry-wire` detour, the types just
//! live here.
//!
//! What reads issues for an answer takes the [`Viewer`] it is for. The
//! `_unfiltered` functions read them for whoever asks: they are for checks, the
//! index and counters, and nothing of what they give may be answered without
//! [`IssueMeta::visible_to`].

use crate::storage::scan::{Entries, Undecodable, is_undecodable, read_entries};
use crate::storage::thread::{Thread, append_to_thread, list_thread};
use crate::storage::{
    CREATE_ATTEMPTS, READ_CONCURRENCY, REPOS_PREFIX, highest_number, highest_with_entries, issue_marks,
    require_reader_floor,
};
use anyhow::{Result, bail};
use futures::stream::{self, StreamExt, TryStreamExt};
use gitquarry_config::{CONFIDENTIAL_READER_FLOOR, TIME_READER_FLOOR};
use gitquarry_wire::authorship::Signature;
use gitquarry_wire::tracker::{CLOSED_STATE_ID, OPEN_STATE_ID, Viewer, WorkflowState};
use gitquarry_wire::{PartialListing, Uid};
use s3db::Collection;
use s3db::{Backend, Cas};
use s3db_crypto::Cipher;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum IssueStatus {
    #[default]
    Open,
    Closed,
}

/// Why an issue is in a terminal state, stored beside
/// [`IssueMeta::closed_at`]. Variants are only ever added; one this build
/// doesn't know reads as [`Self::Unknown`] instead of failing the issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CloseReason {
    /// A user closed it: the close action, a transition or a board move.
    Manual,
    /// Merging merge request `number`, linked to close it or whose text said
    /// `closes #N`.
    MergeRequest { number: u64 },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct IssueMeta {
    #[serde(default)]
    pub number: u64,
    #[serde(default)]
    pub title: String,
    /// Markdown, same rendering path as a PR description.
    #[serde(default)]
    pub body: String,
    /// The id of a state in the repo's workflow
    /// (`gitquarry_wire::tracker::WorkflowState`), validated against it when
    /// written. Empty on an issue stored before workflow states existed:
    /// read it through [`IssueMeta::state_id`], which falls back to
    /// [`Self::status`].
    #[serde(default)]
    pub state: String,
    /// What a release without workflow states reads as the issue's status,
    /// kept in step with [`Self::state`] by [`IssueMeta::set_state`] so
    /// rolling back doesn't lose or reopen anything. Nothing here reads it,
    /// except [`IssueMeta::state_id`] on an issue that predates `state`.
    #[serde(default)]
    pub status: IssueStatus,
    #[serde(default)]
    pub author: String,
    /// The account behind [`Self::author`], whose name another can take once it is
    /// deleted. `None` on an issue filed before this field, or rewritten since by a
    /// tracker without it: see [`Self::signature`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_uid: Option<Uid>,
    /// Usernames, validated against `access::list_all_users` at edit time
    /// (`domain::issue::edit`). What an assignee may do is decided by
    /// [`Self::assignee_uids`].
    #[serde(default)]
    pub assignees: Vec<String>,
    /// The account behind each of [`Self::assignees`] when it was assigned; one
    /// is missing as [`Self::author_uid`] is.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub assignee_uids: BTreeMap<String, Uid>,
    /// Label names, validated against the repo's own `RepoConfig.labels`
    /// vocabulary at edit time. A name that no longer resolves (its label
    /// was deleted from the repo since) is just absent from the rendered
    /// pills — harmless orphan reference, no cleanup needed, same tolerance
    /// as a deleted user still listed in `Group::owners`.
    #[serde(default)]
    pub labels: Vec<String>,
    /// A milestone number ([`super::milestones::MilestoneMeta::number`]),
    /// validated against `super::milestones::get_milestone` at edit time
    /// (`domain::issue::edit`) — `None` for "no milestone", same optional-
    /// single-value shape a milestone's own not-a-vec design implies (an
    /// issue belongs to at most one). A number that no longer resolves
    /// (its milestone was deleted) reads back as if unset, same orphan-
    /// reference tolerance `labels`'s own doc comment describes.
    #[serde(default)]
    pub milestone: Option<u64>,
    /// The issue this one is part of, in the same repo; an "epic" is just an
    /// issue other issues name here. Children are never stored on the
    /// parent: they are found through the derived issue index
    /// (`storage::issue_index`), or by scanning for this field when it can't
    /// answer (`domain::issue::relations`).
    /// Checked for cycles when written, but a read walking the chain still
    /// stops after a bounded depth, since two concurrent edits can each pass
    /// the check and close a loop between them.
    ///
    /// This and the three fields below are skipped when empty, so an issue
    /// that never used them is stored exactly as before. A tracker built
    /// before they existed reads such an issue fine, but drops all four when
    /// it rewrites it (any edit, transition or close).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u64>,
    /// Issues this one blocks. Mirrors the other side's
    /// [`Self::blocked_by`]; the pair can disagree after a crash between the
    /// two writes (`domain::issue::edit_relations`), so readers take the
    /// union of both sides rather than trusting either alone. A pair with a
    /// confidential issue is only added to that one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<u64>,
    /// Issues blocking this one; see [`Self::blocks`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by: Vec<u64>,
    /// Unitless story points, not time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate: Option<u32>,
    /// Minutes the work is expected to take, what the time logged on the issue
    /// (`storage::issue_time`) is compared with; nothing to do with
    /// [`Self::estimate`]. A tracker built before this field would drop it when
    /// rewriting the issue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_estimate: Option<u32>,
    /// An `IssueChoice::id` from the repo's effective priorities, checked
    /// against them when written (`domain::issue::edit`). The id may later
    /// be removed from the set; readers then show it bare and sort it as
    /// unset. Skipped when `None` like the fields above, with the same
    /// consequence: a tracker built before this field drops it (and
    /// [`Self::kind`]) when it rewrites the issue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    /// As [`Self::priority`], from the repo's effective kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    /// Who moved the issue into a terminal state, as the `actor` the caller
    /// presented — a username for a manual close, `!N` for the auto-close a
    /// merged merge request triggered. `None` while open; cleared on
    /// reopen. Skipped when `None` like the other optional fields, so an
    /// issue that was never closed stores byte-identically to before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_by: Option<String>,
    /// When [`Self::closed_by`] moved the issue into a terminal state,
    /// same RFC-3339 stamp `created_at`/`updated_at` use; cleared on reopen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
    /// Set and cleared with [`Self::closed_at`]. `None` on an issue closed
    /// before reasons were recorded, as well as on an open one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_reason: Option<CloseReason>,
    /// While set, only a caller at `Developer` or above may comment or edit
    /// a comment (`domain::issue::add_comment_as`, `edit_comment`). Skipped
    /// when `false`, so an issue never locked stores byte-identically to
    /// before; a tracker built before this field drops it when it rewrites
    /// the issue, which unlocks it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locked: bool,
    /// Listed first on the repo's issue list while open; at most
    /// `domain::issue::MAX_PINNED` issues of a repo carry it, closed ones
    /// included. Skipped when `false`, with the same rollback consequence
    /// as [`Self::locked`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// Kept from everyone but `Developer` and above on the repo and
    /// [`Self::readers`]. A tracker built before this field would show the
    /// issue to anyone and drop the mark when rewriting it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confidential: bool,
    /// The accounts of [`Self::author`] and [`Self::assignees`] while
    /// [`Self::confidential`], and what decides instead of those names: a name
    /// passes to whoever takes it after its account is deleted. One of them
    /// whose account can't be told is left out. Means nothing on a public issue.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readers: Vec<Uid>,
}

impl IssueMeta {
    /// Whether an answer to `viewer` may say anything of the issue, that it
    /// exists included. Every other check of who sees an issue calls this one.
    pub fn visible_to(&self, viewer: &Viewer) -> bool {
        !self.confidential || viewer.sees_confidential() || viewer.uid().is_some_and(|uid| self.readers.contains(uid))
    }

    pub fn signature(&self) -> Signature<'_> {
        Signature {
            username: &self.author,
            uid: self.author_uid.as_ref(),
            at: &self.created_at,
        }
    }

    /// Each assignee. When one with no uid was assigned isn't stored, only that
    /// whoever had the name before the issue was filed has it still.
    pub fn assigned(&self) -> impl Iterator<Item = Signature<'_>> {
        self.assignees.iter().map(|username| Signature {
            username,
            uid: self.assignee_uids.get(username),
            at: &self.created_at,
        })
    }

    /// Everyone who takes part in the issue: its author and its assignees.
    pub fn participants(&self) -> impl Iterator<Item = Signature<'_>> {
        std::iter::once(self.signature()).chain(self.assigned())
    }

    /// The issues it names as its parent or in a dependency.
    pub fn linked(&self) -> impl Iterator<Item = u64> {
        self.parent.iter().chain(&self.blocks).chain(&self.blocked_by).copied()
    }

    /// Takes away the parent and the dependencies that `keep` refuses.
    pub fn retain_links(&mut self, keep: impl Fn(u64) -> bool) {
        self.parent = self.parent.filter(|parent| keep(*parent));
        self.blocks.retain(|number| keep(*number));
        self.blocked_by.retain(|number| keep(*number));
    }

    /// The issue's workflow state id. An issue stored before workflow states
    /// existed maps its old `Open`/`Closed` onto the ids of the default
    /// pair, which is the workflow every repo started with; no stored issue
    /// is ever rewritten for this.
    pub fn state_id(&self) -> &str {
        if !self.state.is_empty() {
            return &self.state;
        }
        match self.status {
            IssueStatus::Open => OPEN_STATE_ID,
            IssueStatus::Closed => CLOSED_STATE_ID,
        }
    }

    /// Open unless its state is terminal in `states`. A state id `states`
    /// doesn't have (deleted while an issue was moving into it) counts as
    /// open, so the issue stays in front of someone instead of vanishing
    /// into the closed list.
    pub fn is_open(&self, states: &[WorkflowState]) -> bool {
        let id = self.state_id();
        !states.iter().any(|s| s.id == id && s.terminal)
    }

    pub fn status(&self, states: &[WorkflowState]) -> IssueStatus {
        if self.is_open(states) {
            IssueStatus::Open
        } else {
            IssueStatus::Closed
        }
    }

    pub fn set_state(&mut self, state: &WorkflowState) {
        self.state.clone_from(&state.id);
        self.status = if state.terminal {
            IssueStatus::Closed
        } else {
            IssueStatus::Open
        };
    }
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct IssueComment {
    #[serde(default)]
    pub author: String,
    /// As [`IssueMeta::author_uid`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_uid: Option<Uid>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: String,
    /// Set while it is written on a confidential issue, until the issue is known not
    /// to have been made public meanwhile (`domain::issue::publish`); for good if the
    /// writer died in between. On a public issue it is only told to whoever sees every
    /// confidential one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsettled: bool,
}

impl IssueComment {
    pub fn signature(&self) -> Signature<'_> {
        Signature {
            username: &self.author,
            uid: self.author_uid.as_ref(),
            at: &self.created_at,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct IssueCounter {
    #[serde(default)]
    next: u64,
}

/// Reserved key in every repo's issues collection, never a valid issue
/// number (numbers start at 1) — same convention as
/// `pull_requests::COUNTER_KEY`.
const COUNTER_KEY: &str = "_counter";

/// Same retry bound as `pull_requests::COUNTER_MAX_RETRIES`.
const COUNTER_MAX_RETRIES: u32 = 8;

/// Everyone who writes in the thread of one confidential issue at once rewrites it.
const REWRITE_ATTEMPTS: u32 = 16;

pub fn issues_collection(uid: &Uid) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/issues")).without_history()
}

/// Mints the next sequential issue number for this repo — same CAS get/
/// increment/put retry loop as `pull_requests::next_pr_number`, against its
/// own counter (issue numbers and PR numbers are independent sequences,
/// same as GitHub's are not).
pub async fn next_issue_number(backend: &dyn Backend, cipher: &Cipher, uid: &Uid) -> Result<u64> {
    mint(backend, cipher, uid, 1).await
}

/// [`next_issue_number`], but not below `at_least`.
async fn mint(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, at_least: u64) -> Result<u64> {
    let collection = issues_collection(uid);
    for attempt in 1..=COUNTER_MAX_RETRIES {
        let (counter, etag) = collection.get::<IssueCounter>(backend, cipher, COUNTER_KEY).await?;
        let number = counter.map_or(at_least, |c| c.next.max(at_least));
        let updated = IssueCounter { next: number + 1 };
        match collection
            .put(backend, cipher, COUNTER_KEY, &updated, etag.as_deref())
            .await?
        {
            Cas::Ok => return Ok(number),
            Cas::Conflict if attempt < COUNTER_MAX_RETRIES => {
                crate::storage::cas_retry_backoff(attempt).await;
                continue;
            }
            Cas::Conflict => break,
        }
    }
    bail!("too many CAS conflicts minting an issue number (giving up after {COUNTER_MAX_RETRIES} attempts)")
}

/// Stores `issue` as a new issue and gives it its number, whatever it came
/// with.
///
/// A counter behind the numbers taken, as a restore of an earlier release left
/// it, is moved past them all: no issue is replaced and no number given twice.
///
/// # Errors
///
/// The bucket failed, or every number tried was taken; no issue was created
/// in the latter case.
pub async fn create_issue(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, issue: &mut IssueMeta) -> Result<()> {
    issue.number = next_issue_number(backend, cipher, uid).await?;
    for _ in 0..CREATE_ATTEMPTS {
        if put_issue(backend, cipher, uid, issue, None).await? == Cas::Ok {
            return Ok(());
        }
        tracing::warn!(repo = %uid, number = issue.number, "issue number already taken; moving the counter past them all");
        // What was asked or logged on an issue that is gone would otherwise turn up
        // on the new one.
        let named = highest_with_entries(backend, uid).await?;
        let highest = highest_number(&issues_collection(uid), backend).await?.max(named);
        issue.number = mint(backend, cipher, uid, highest + 1).await?;
    }
    bail!("issue number collision: {CREATE_ATTEMPTS} numbers in a row were already taken")
}

/// [`get_issue_unfiltered`] for an answer to `viewer`: one they may not see is
/// `None`, as if it had never been filed. So is one that can't be parsed, unless
/// they see every issue: it may be confidential, and an error would tell that it
/// is there.
pub async fn get_issue(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    viewer: &Viewer,
    number: u64,
) -> Result<(Option<IssueMeta>, Option<String>)> {
    match get_issue_unfiltered(backend, cipher, uid, number).await {
        Ok((Some(issue), etag)) if issue.visible_to(viewer) => Ok((Some(issue), etag)),
        Ok(_) => Ok((None, None)),
        Err(e) if !viewer.sees_confidential() && is_undecodable(&e) => Ok((None, None)),
        Err(e) => Err(e),
    }
}

/// Current metadata for `number` and its etag; `None` if no such issue exists.
pub async fn get_issue_unfiltered(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
) -> Result<(Option<IssueMeta>, Option<String>)> {
    issues_collection(uid).get(backend, cipher, &number.to_string()).await
}

/// Compare-and-swap write, keyed by `issue.number` — same
/// create-or-edit dual role as `pull_requests::put_pull_request`.
///
/// # Errors
///
/// The bucket failed, or `issue` is confidential and a release that would show
/// it to anyone can still open the bucket, or it has a time estimate and one that
/// would drop it can. Nothing was written in the latter cases.
pub async fn put_issue(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    issue: &IssueMeta,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    if issue.confidential {
        require_reader_floor(backend, cipher, CONFIDENTIAL_READER_FLOOR, "confidential issue").await?;
        // A new issue was never read as public, so nobody keeps it as one.
        if expected_etag.is_some() {
            issue_marks::announce(backend, cipher, uid, issue.number).await?;
        }
    }
    if issue.time_estimate.is_some() {
        require_reader_floor(backend, cipher, TIME_READER_FLOOR, "time estimate").await?;
    }
    issues_collection(uid)
        .put(backend, cipher, &issue.number.to_string(), issue, expected_etag)
        .await
}

/// Writes issue `number` over itself if it is confidential, which gives it another
/// etag since no two seals of it are alike: every write decided on an earlier read
/// of it fails from here on. `false` if it is public, or gone.
///
/// # Errors
///
/// The bucket failed, or others kept writing it. Whether it is confidential isn't
/// known then.
pub async fn rewrite_if_confidential(backend: &dyn Backend, cipher: &Cipher, uid: &Uid, number: u64) -> Result<bool> {
    let (collection, name) = (issues_collection(uid), number.to_string());
    for attempt in 1..=REWRITE_ATTEMPTS {
        let (issue, etag) = collection.get::<IssueMeta>(backend, cipher, &name).await?;
        let Some(issue) = issue.filter(|issue| issue.confidential) else {
            return Ok(false);
        };
        if collection.put(backend, cipher, &name, &issue, etag.as_deref()).await? == Cas::Ok {
            return Ok(true);
        }
        crate::storage::cas_retry_backoff(attempt).await;
    }
    bail!("too many CAS conflicts rewriting issue {number} (giving up after {REWRITE_ATTEMPTS} attempts)")
}

/// Every issue currently stored for this repo, newest-number-first. Skips
/// [`COUNTER_KEY`] and every name with a `/`: `list_names` scans the whole
/// prefix, so each issue's comment thread (`<number>/comments/...`) comes
/// back too, and an `IssueComment` deserializes as an all-default
/// `IssueMeta` (a phantom issue #0). Same filter as
/// `gitquarry_core::storage::merge_requests::list_merge_requests`.
///
/// # Errors
///
/// The listing, or the first issue that can't be read or decrypted: left
/// out, it would look like it never existed. One deleted since the listing is
/// skipped.
pub async fn list_issues_unfiltered(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
) -> Result<Vec<IssueMeta>> {
    Ok(found(scan_issues(backend, cipher, uid, Undecodable::Fail).await?).issues)
}

/// [`list_issues_unfiltered`] for a page or an answer that shows them: an issue that
/// was decrypted but can't be parsed is logged and counted instead of failing
/// the rest. The caller must show the count, and anything that writes from the
/// listing must use [`list_issues_unfiltered`].
///
/// # Errors
///
/// As [`list_issues_unfiltered`] for anything else, a failed decrypt included: that is
/// the wrong key or tampering, not one damaged record.
pub async fn list_readable_issues_unfiltered(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
) -> Result<PartialListing<IssueMeta>> {
    let scanned = scan_issues(backend, cipher, uid, Undecodable::Skip).await?;
    Ok(PartialListing {
        unreadable: scanned.undecodable.len(),
        items: found(scanned).issues,
    })
}

/// Issues read to show them, and which ones exist but couldn't be parsed.
#[derive(Debug)]
pub struct FoundIssues {
    pub issues: Vec<IssueMeta>,
    /// Whoever shows `issues` must say that these are missing, and a write
    /// must not be decided around them.
    pub unreadable: BTreeSet<u64>,
}

impl FoundIssues {
    /// Nothing was there, damaged or not.
    pub fn is_empty(&self) -> bool {
        self.issues.is_empty() && self.unreadable.is_empty()
    }

    /// Leaves out what an answer to `viewer` may not tell of: the issues they
    /// may not see and, unless they see every one, which can't be parsed.
    pub fn keep_visible_to(&mut self, viewer: &Viewer) {
        self.issues.retain(|issue| issue.visible_to(viewer));
        if !viewer.sees_confidential() {
            self.unreadable.clear();
        }
    }
}

/// Leaves out of `unreadable` a name that isn't a number: no page or link can
/// lead to such a record.
fn found(entries: Entries<IssueMeta>) -> FoundIssues {
    FoundIssues {
        issues: entries.items.into_iter().map(|(_name, issue, _etag)| issue).collect(),
        unreadable: entries
            .undecodable
            .iter()
            .filter_map(|name| name.parse().ok())
            .collect(),
    }
}

/// [`list_readable_issues_unfiltered`] for a caller that needs to know which issues are
/// damaged, not only how many.
///
/// # Errors
///
/// As [`list_readable_issues_unfiltered`].
pub async fn scan_readable_issues_unfiltered(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
) -> Result<FoundIssues> {
    Ok(found(scan_issues(backend, cipher, uid, Undecodable::Skip).await?))
}

async fn scan_issues(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
    undecodable: Undecodable,
) -> Result<Entries<IssueMeta>> {
    let collection = issues_collection(uid);
    let mut names = collection.list_names(backend.as_ref()).await?;
    names.retain(|name| name != COUNTER_KEY && !name.contains('/'));
    let mut issues: Entries<IssueMeta> =
        read_entries(&collection, names, backend.as_ref(), cipher, uid, "issue", undecodable).await?;
    issues
        .items
        .sort_unstable_by_key(|(_name, issue, _etag)| std::cmp::Reverse(issue.number));
    Ok(issues)
}

/// The issues among `numbers` that exist, in the order asked for; a number
/// with no issue is left out. Costs one get per number rather than a scan
/// of the repo, for a caller that already knows which issues it needs.
///
/// # Errors
///
/// The first read that fails, since a caller can't tell a missing issue from
/// an unreadable one otherwise.
pub async fn get_issues_unfiltered(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    numbers: &[u64],
) -> Result<Vec<IssueMeta>> {
    let collection = issues_collection(uid);
    let collection = &collection;
    let found: Vec<Option<IssueMeta>> = stream::iter(numbers.iter().copied())
        .map(|number| async move {
            let (issue, _etag) = collection
                .get::<IssueMeta>(backend, cipher, &number.to_string())
                .await?;
            anyhow::Ok(issue)
        })
        .buffered(READ_CONCURRENCY)
        .try_collect()
        .await?;
    Ok(found.into_iter().flatten().collect())
}

/// [`get_issues_unfiltered`] for a page that shows them: one that was decrypted but can't
/// be parsed is logged and named in the answer instead of failing the rest.
///
/// # Errors
///
/// As [`get_issues_unfiltered`] for anything else, a failed decrypt included.
pub async fn get_readable_issues_unfiltered(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    numbers: &[u64],
) -> Result<FoundIssues> {
    let names = numbers.iter().map(u64::to_string).collect();
    let entries = read_entries(
        &issues_collection(uid),
        names,
        backend,
        cipher,
        uid,
        "issue",
        Undecodable::Skip,
    )
    .await?;
    Ok(found(entries))
}

/// [`get_readable_issues_unfiltered`] for an answer to `viewer`: one they may
/// not see is left out, as a number with no issue is. One that can't be parsed
/// is only named to whoever sees every issue, see [`get_issue`].
///
/// # Errors
///
/// As [`get_readable_issues_unfiltered`].
pub async fn get_readable_issues(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    viewer: &Viewer,
    numbers: &[u64],
) -> Result<FoundIssues> {
    let mut found = get_readable_issues_unfiltered(backend, cipher, uid, numbers).await?;
    found.keep_visible_to(viewer);
    Ok(found)
}

fn issue_comments_collection(uid: &Uid, number: u64) -> Collection {
    Collection::new_owned(format!("{REPOS_PREFIX}/{uid}/issues/{number}/comments")).without_history()
}

/// Appends one comment to `number`'s thread — built on the shared
/// append-only thread helper `pull_requests` also uses. Gives its key back.
pub async fn add_issue_comment(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    comment: &IssueComment,
) -> Result<String> {
    let collection = issue_comments_collection(uid, number);
    append_to_thread(&collection, backend, cipher, comment, "issue comment").await
}

fn comment_thread(uid: &Uid, number: u64) -> Thread<'_> {
    Thread {
        collection: issue_comments_collection(uid, number),
        uid,
        what: format!("comment of issue {number}"),
    }
}

/// Every comment on `number`, oldest first (chronological), paired with its
/// storage key — needed to later target one specific comment for
/// [`get_issue_comment`]/[`put_issue_comment`]/[`delete_issue_comment`]: the
/// thread key is the comment's only id.
///
/// # Errors
///
/// The listing, or the first comment that can't be read, decrypted or parsed.
pub async fn list_issue_comments(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
    number: u64,
) -> Result<Vec<(String, IssueComment)>> {
    let found = list_thread(comment_thread(uid, number), backend.as_ref(), cipher, Undecodable::Fail).await?;
    Ok(found
        .items
        .into_iter()
        .map(|(id, comment, _etag)| (id, comment))
        .collect())
}

/// [`list_issue_comments`] for a page or an answer that shows them, each with
/// its etag, what an edit of it is checked against. As in
/// [`list_readable_issues_unfiltered`], a comment that can't be parsed is logged and
/// counted instead of failing the rest, and the caller must show the count.
///
/// # Errors
///
/// As [`list_issue_comments`] for anything else, a failed decrypt included.
pub async fn list_readable_issue_comments(
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    uid: &Uid,
    number: u64,
) -> Result<PartialListing<(String, IssueComment, Option<String>)>> {
    let found = list_thread(comment_thread(uid, number), backend.as_ref(), cipher, Undecodable::Skip).await?;
    Ok(PartialListing {
        items: found.items,
        unreadable: found.undecodable.len(),
    })
}

pub async fn get_issue_comment(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    comment_id: &str,
) -> Result<(Option<IssueComment>, Option<String>)> {
    issue_comments_collection(uid, number)
        .get(backend, cipher, comment_id)
        .await
}

pub async fn put_issue_comment(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    comment_id: &str,
    comment: &IssueComment,
    expected_etag: Option<&str>,
) -> Result<Cas> {
    issue_comments_collection(uid, number)
        .put(backend, cipher, comment_id, comment, expected_etag)
        .await
}

/// Soft-delete: s3db keeps an archived copy.
///
/// # Errors
///
/// The comment is still there, or whether it is couldn't be told.
pub async fn delete_issue_comment(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    number: u64,
    comment_id: &str,
) -> Result<()> {
    issue_comments_collection(uid, number)
        .delete(backend, cipher, comment_id)
        .await?;
    Ok(())
}
