//! Every mutation of a [`crate::storage::issues::IssueMeta`] goes through
//! here — transport-agnostic, `anyhow::Result`, no CSRF/session/audit
//! concerns, those stay in `webui::repo::issues`.
//!
//! Unlike a pull request, an issue has no merge/diff/shadow-ref machinery —
//! it's just a title, a markdown body, a status, labels, and assignees.

use crate::domain::{DomainError, check_version, milestone};
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, FoundIssues, IssueMeta, IssueStatus};
use crate::storage::milestones::{self, MilestoneStatus};
use anyhow::{Context, Result, bail};
use gitquarry_config::CONFIDENTIAL_READER_FLOOR;
use gitquarry_i18n::Locale;
use gitquarry_wire::Uid;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::{
    IssueFieldIdsInUse, MAX_ISSUE_ASSIGNEES, MAX_ISSUE_ESTIMATE, MAX_ISSUE_LABELS, ParentChange, TimeEstimateChange,
    Viewer, WorkflowState, version_without_thread,
};
use s3db::Cas;
use seen::Seen;
use std::collections::BTreeSet;

mod authors;
mod change;
mod comments;
pub mod events;
mod index;
mod levels;
mod mentions;
mod merge_links;
mod moderation;
mod notices;
mod publish;
pub mod questions;
mod relations;
mod seen;
pub mod subscription;
pub mod time;
mod workflow;
mod write;

pub use authors::Requester;
pub use change::{IssueChange, change};
pub use comments::{
    CommentEdit, CommentRef, add_comment, add_comment_as, delete_comment, edit_comment, list_comments_unfiltered,
    list_readable_comments,
};
pub use mentions::{MergeRequestMentions, merge_request_mentions};
pub use merge_links::{
    MergeLinksEdit, MergeRequestIssue, MergeRequestIssues, edit_merge_request_issues, linked_merge_requests,
    merge_request_issues,
};
pub use moderation::{FlagChange, IssueFlag, MAX_PINNED, set_flag};
pub use relations::{
    ChildAround, ChildDetail, IssueRef, IssueRefs, IssueRelations, RelatedEdit, RelatedIssues, RelationsEdit,
    edit_related, edit_relations, related, relations,
};
pub(super) use seen::hidden_from;
pub use workflow::{close, close_referenced_by_merge_request, reopen, transition};

/// Duplicated from `gitquarry_core::validate::validate_issue_title` — a
/// small, pure text check, not worth a shared crate for it.
const MAX_ISSUE_TITLE_LEN: usize = 256;

fn validate_issue_title(title: &str) -> Result<String> {
    let title = title.trim();
    if title.is_empty() || title.len() > MAX_ISSUE_TITLE_LEN {
        bail!(DomainError::Invalid(format!(
            "empty or too-long task title (max {MAX_ISSUE_TITLE_LEN} bytes)"
        )));
    }
    if title.contains(|c: char| c.is_control()) {
        bail!(DomainError::Invalid(
            "invalid task title (control characters)".to_string()
        ));
    }
    Ok(title.to_string())
}

/// Every issue page fetches, decrypts and renders the body and each comment
/// in full, and resolves every `#N` in them, so an unbounded one makes a
/// single page view arbitrarily expensive for whoever opens it.
const MAX_BODY_BYTES: usize = 64 * 1024;

fn validate_body(body: &str) -> Result<()> {
    if body.len() > MAX_BODY_BYTES {
        bail!(DomainError::Invalid(format!(
            "text too long (max {MAX_BODY_BYTES} bytes)"
        )));
    }
    Ok(())
}

/// An issue's priority and kind ids, each `None` for unset. Every `Some` id
/// must be in the repo's effective set (`RepoConfig.issue_priorities`/
/// `issue_kinds`, defaults applied) when written.
#[derive(Default, Clone, Copy)]
pub struct IssueFields<'a> {
    pub priority: Option<&'a str>,
    pub kind: Option<&'a str>,
}

/// Owned, validated [`IssueFields`] for `issue`, `None` for one being created;
/// beside it, the parent it ends up with.
/// An id equal to the one the issue already holds passes unchecked, so an
/// issue whose priority or kind was removed from the set, or whose place in
/// the hierarchy its kind no longer allows, can still be edited without
/// touching it. Asks core for the sets only when there is an id to check.
async fn validate_fields(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    fields: IssueFields<'_>,
    issue: Option<(&IssueMeta, Option<u64>)>,
    locale: Locale,
) -> Result<(Option<String>, Option<String>)> {
    let held = |field: fn(&IssueMeta) -> &Option<String>| issue.and_then(|(issue, _)| field(issue).as_deref());
    let priority = fields.priority.filter(|id| held(|issue| &issue.priority) != Some(*id));
    let kind = fields.kind.filter(|id| held(|issue| &issue.kind) != Some(*id));
    if priority.is_some() || kind.is_some() {
        let choices = state.core.issue_fields(target.uid.as_str()).await?;
        if let Some(id) = priority
            && !choices.priorities.iter().any(|c| c.id == id)
        {
            bail!(DomainError::Invalid(i18n::unknown_priority(locale, id)));
        }
        if let Some(id) = kind {
            if !choices.kinds.iter().any(|c| c.id == id) {
                bail!(DomainError::Invalid(i18n::unknown_kind(locale, id)));
            }
            if let Some((issue, parent)) = issue {
                levels::check_new_kind(state, target, viewer, issue, (parent, id), &choices.kinds, locale).await?;
            }
        }
    }
    Ok((fields.priority.map(str::to_string), fields.kind.map(str::to_string)))
}

/// The number of an issue being created until storage gives it its own: one
/// that no text mentions, since a mention of its own number isn't a link.
const UNNUMBERED: u64 = u64::MAX;

/// [`create_with_fields`] with neither priority nor kind set.
pub async fn create(
    state: &TrackerState,
    target: &TrackerTarget,
    title: &str,
    body: &str,
    author: &str,
) -> Result<IssueMeta> {
    create_with_fields(state, target, title, body, author, IssueFields::default(), Locale::En).await
}

/// [`create_issue`] with no parent.
pub async fn create_with_fields(
    state: &TrackerState,
    target: &TrackerTarget,
    title: &str,
    body: &str,
    author: &str,
    fields: IssueFields<'_>,
    locale: Locale,
) -> Result<IssueMeta> {
    let new = NewIssue {
        title,
        body,
        author,
        fields,
        ..NewIssue::default()
    };
    // It names no other issue, so there is nothing that whoever files it might not see.
    create_issue(state, target, &Viewer::public(), new, locale).await
}

#[derive(Default)]
pub struct NewIssue<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub author: &'a str,
    pub author_uid: Option<&'a Uid>,
    pub fields: IssueFields<'a>,
    /// An issue of the same repo, whose kind's level must allow the new one's.
    pub parent: Option<u64>,
    /// Each one of the repo's labels; a repeated one counts once.
    pub labels: &'a [String],
    /// Each an account that can be assigned on the repo; a repeated one counts
    /// once.
    pub assignees: &'a [String],
    /// An open milestone of the repo.
    pub milestone: Option<u64>,
    /// Story points, at most [`MAX_ISSUE_ESTIMATE`].
    pub estimate: Option<u32>,
    /// Filed as confidential, which whoever can file an issue may do. The
    /// author among its readers is the viewer.
    pub confidential: bool,
}

/// # Errors
///
/// An invalid title or body, a priority or kind id outside the repo's
/// effective sets, a parent that doesn't exist, that `viewer` may not see
/// (told as if it didn't) or that the levels don't allow,
/// an unknown label, account or milestone, a closed milestone, too many labels
/// or assignees, an estimate out of range, or a confidential issue filed by no
/// account or assigned by a viewer who doesn't see every one (nothing is written
/// then), or a failed core or storage call.
pub async fn create_issue(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    new: NewIssue<'_>,
    locale: Locale,
) -> Result<IssueMeta> {
    let title = validate_issue_title(new.title)?;
    validate_body(new.body)?;
    let (priority, kind) = validate_fields(state, target, viewer, new.fields, None, locale).await?;
    if new.estimate.is_some_and(|points| points > MAX_ISSUE_ESTIMATE) {
        bail!(DomainError::Invalid(i18n::estimate_out_of_range(
            locale,
            MAX_ISSUE_ESTIMATE
        )));
    }
    check_counts(new.labels.len(), new.assignees.len())?;
    let labels = known_labels(state, target, new.labels.iter().map(String::as_str), locale).await?;
    let mut assignees: Vec<String> = Vec::with_capacity(new.assignees.len());
    for username in new.assignees {
        if !assignees.contains(username) {
            change::require_assignable(state, target, &[], username, locale).await?;
            assignees.push(username.clone());
        }
    }
    if let Some(number) = new.milestone
        && find_milestone(state, target, number, locale).await?.status == MilestoneStatus::Closed
    {
        bail!(DomainError::Invalid(i18n::milestone_closed(locale, number)));
    }
    let readers = if new.confidential {
        write::first_readers(state, viewer, &assignees, locale).await?
    } else {
        Vec::new()
    };
    let assignee_uids = write::assignee_uids(state, &IssueMeta::default(), &assignees).await?;
    let states = workflow_states(state, target).await?;
    let initial = first_state(&states, false)?;
    let stamp = now_stamp();
    let mut issue = IssueMeta {
        number: UNNUMBERED,
        title,
        body: new.body.to_string(),
        author: new.author.to_string(),
        author_uid: new.author_uid.cloned(),
        parent: new.parent,
        priority,
        kind,
        labels,
        assignees,
        assignee_uids,
        milestone: new.milestone,
        estimate: new.estimate,
        confidential: new.confidential,
        readers,
        created_at: stamp.clone(),
        updated_at: stamp,
        ..IssueMeta::default()
    };
    if let Some(parent) = new.parent {
        relations::check_reparent(state, target, viewer, &issue, parent, locale).await?;
    }
    issue.set_state(initial);
    if issue.confidential {
        write::require_reader_floor(state, CONFIDENTIAL_READER_FLOOR, "confidential issue").await?;
    }
    // An issue that names no other one needs no entry: a reader takes a
    // missing entry as empty facts.
    let indexed = !index::own_links(&issue).is_empty();
    let marker = if indexed {
        index::begin(state, target).await
    } else {
        None
    };
    let created = issues::create_issue(state.backend.as_ref(), &state.cipher, &target.uid, &mut issue).await;
    if indexed {
        index::finish(state, target, marker, &[issue.number]).await;
    }
    created?;
    milestone::move_counts(
        state,
        target,
        issue.number,
        None,
        milestone::counted_in(&issue, &states),
    )
    .await;
    announce(
        state,
        target,
        &issue,
        gitquarry_wire::tracker::TrackerEventKind::IssueOpened { number: issue.number },
    )
    .await;
    let news = notices::News::of_issue(&IssueMeta::default(), &issue);
    notices::announce(state, target, issue.number, (new.author, new.author_uid), news);
    Ok(issue)
}

/// Tells core what happened to `issue`, for the repo's webhooks. Nothing of a
/// confidential one: whoever runs the receiver may not be among its readers.
async fn announce(
    state: &TrackerState,
    target: &TrackerTarget,
    issue: &IssueMeta,
    kind: gitquarry_wire::tracker::TrackerEventKind,
) {
    if issue.confidential {
        return;
    }
    let event = gitquarry_wire::tracker::TrackerEvent {
        repo_uid: target.uid.clone(),
        kind,
    };
    state.core.push_event(&event).await;
}

/// Issue `number` whoever asks, for a check: an answer takes [`get_versioned`].
pub async fn get_unfiltered(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<Option<IssueMeta>> {
    let (issue, _etag) =
        issues::get_issue_unfiltered(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
    Ok(issue)
}

/// The issue as `viewer` may see it, its links to the issues they may not see
/// left out, plus its version: an opaque token of all it says to them, what
/// [`IssueEdit::expected_version`] is checked against. Not `updated_at`, which
/// two edits within the same second would share. That of a confidential issue
/// covers its thread too for a viewer who may take the mark off, which is checked
/// against it whole; the thread doesn't count for any other edit.
pub async fn get_versioned(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
) -> Result<Option<(IssueMeta, String)>> {
    let (issue, _etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, viewer, number).await?;
    match issue {
        Some(issue) => {
            let (issue, version) = versioned(state, target, viewer, issue).await?;
            let version = publish::with_thread(state, target, viewer, &issue, version).await?;
            Ok(Some((issue, version)))
        }
        None => Ok(None),
    }
}

/// `issue`, as stored, turned into what [`get_versioned`] gives, but for what the
/// version says of its thread.
async fn versioned(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    issue: IssueMeta,
) -> Result<(IssueMeta, String)> {
    let mut issue = [issue];
    Seen::new(state, target, viewer).clear_links(&mut issue).await?;
    let [issue] = issue;
    let version = seen::version(&issue)?;
    Ok((issue, version))
}

/// Refuses an edit of `issue`, as stored, that `viewer` made against another
/// version than the one [`get_versioned`] gives them now.
async fn check_issue_version(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    issue: &IssueMeta,
    expected: Option<&str>,
    locale: Locale,
) -> Result<()> {
    if expected.is_none() {
        return Ok(());
    }
    let (_issue, version) = versioned(state, target, viewer, issue.clone()).await?;
    check_version(expected.map(version_without_thread), Some(&version), locale)
}

/// The issues among `numbers` that exist and `viewer` may see, in the order
/// asked for, each read on its own rather than by scanning the repo. For
/// showing them: one that can't be parsed is only named, see
/// [`issues::get_readable_issues`], and none names an issue that `viewer` may
/// not see.
pub async fn get_many(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    numbers: &[u64],
) -> Result<FoundIssues> {
    let mut found =
        issues::get_readable_issues(state.backend.as_ref(), &state.cipher, &target.uid, viewer, numbers).await?;
    Seen::new(state, target, viewer).clear_links(&mut found.issues).await?;
    Ok(found)
}

/// The repo's workflow as core holds it, in display order, never empty.
/// Open/closed is derived from it on every read, so anything that reports a
/// status needs this alongside the issues.
pub async fn workflow_states(state: &TrackerState, target: &TrackerTarget) -> Result<Vec<WorkflowState>> {
    state.core.workflow_states(target.uid.as_str()).await
}

/// The first terminal (or non-terminal) state in display order. Core only
/// saves a workflow with at least one of each, so a miss is a broken
/// config, not a request to refuse.
fn first_state(states: &[WorkflowState], terminal: bool) -> Result<&WorkflowState> {
    states
        .iter()
        .find(|s| s.terminal == terminal)
        .with_context(|| format!("the repo's workflow has no state with terminal={terminal}"))
}

/// Every issue on `target` whoever asks, newest-first, optionally narrowed to
/// one status.
pub async fn list_unfiltered(
    state: &TrackerState,
    target: &TrackerTarget,
    status_filter: Option<IssueStatus>,
) -> Result<Vec<IssueMeta>> {
    let mut issues = issues::list_issues_unfiltered(&state.backend, &state.cipher, &target.uid).await?;
    if let Some(status) = status_filter {
        let states = workflow_states(state, target).await?;
        issues.retain(|issue| issue.status(&states) == status);
    }
    Ok(issues)
}

/// Every state id at least one issue on `target` is in, open or closed —
/// what core's workflow settings check before deleting a state or flipping
/// its `terminal` flag. A full scan (one get and decrypt per issue, run in
/// parallel by `list_issues_unfiltered`): there is no per-state index, and it only runs
/// when someone saves the workflow. An issue that fails to read fails the
/// call: it could be the only one using the state about to be deleted.
pub async fn state_ids_in_use(state: &TrackerState, target: &TrackerTarget) -> Result<BTreeSet<String>> {
    Ok(
        issues::list_issues_unfiltered(&state.backend, &state.cipher, &target.uid)
            .await?
            .iter()
            .map(|issue| issue.state_id().to_string())
            .collect(),
    )
}

/// Every priority and kind id at least one issue on `target` holds, open or
/// closed — what core's settings check before dropping an entry. Same full
/// scan as [`state_ids_in_use`], failing on an unreadable issue alike.
pub async fn field_ids_in_use(state: &TrackerState, target: &TrackerTarget) -> Result<IssueFieldIdsInUse> {
    let mut in_use = IssueFieldIdsInUse::default();
    for issue in issues::list_issues_unfiltered(&state.backend, &state.cipher, &target.uid).await? {
        in_use.priorities.extend(issue.priority);
        in_use.kinds.extend(issue.kind);
    }
    Ok(in_use)
}

fn check_counts(labels: usize, assignees: usize) -> Result<()> {
    if labels > MAX_ISSUE_LABELS {
        bail!(DomainError::Invalid(format!(
            "too many labels (max {MAX_ISSUE_LABELS})"
        )));
    }
    if assignees > MAX_ISSUE_ASSIGNEES {
        bail!(DomainError::Invalid(format!(
            "too many assignees (max {MAX_ISSUE_ASSIGNEES})"
        )));
    }
    Ok(())
}

/// `names`, each once and in order, all of them labels of the repo. Core is
/// only asked for those when there is a name to check.
async fn known_labels(
    state: &TrackerState,
    target: &TrackerTarget,
    names: impl ExactSizeIterator<Item = &str>,
    locale: Locale,
) -> Result<Vec<String>> {
    let mut labels: Vec<String> = Vec::with_capacity(names.len());
    if names.len() == 0 {
        return Ok(labels);
    }
    let known = state.core.repo_labels(target.uid.as_str()).await?;
    let known: BTreeSet<&str> = known.iter().map(String::as_str).collect();
    for name in names {
        if !known.contains(name) {
            bail!(DomainError::Invalid(i18n::unknown_label(locale, name)));
        }
        if !labels.iter().any(|label| label == name) {
            labels.push(name.to_string());
        }
    }
    Ok(labels)
}

async fn find_milestone(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    locale: Locale,
) -> Result<milestones::MilestoneMeta> {
    let (milestone, _etag) =
        milestones::get_milestone(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
    match milestone {
        Some(milestone) => Ok(milestone),
        None => bail!(DomainError::Invalid(i18n::milestone_not_found(locale, number))),
    }
}

/// Bundled so [`edit`] doesn't cross clippy's `too_many_arguments`.
/// `labels_csv`/`assignees_csv` are comma-separated free text.
pub struct IssueEdit<'a> {
    /// Who makes the edit, recorded on each event it causes.
    pub actor: &'a str,
    pub title: &'a str,
    pub body: &'a str,
    pub labels_csv: &'a str,
    pub assignees_csv: &'a str,
    /// `None` clears the milestone; `Some(number)` must resolve to a real
    /// milestone on `target`.
    pub milestone: Option<u64>,
    /// Replaced whole like the fields above: `None` clears each one.
    pub fields: IssueFields<'a>,
    /// The version (see [`get_versioned`]) the edit was made against;
    /// `None` skips the check, and can't take the mark off a confidential issue.
    pub expected_version: Option<&'a str>,
}

/// What [`edit_with`] leaves as it is stored when it isn't given.
#[derive(Default, Clone, Copy)]
pub struct OptionalEdit {
    pub parent: Option<ParentChange>,
    pub time_estimate: Option<TimeEstimateChange>,
    pub confidential: Option<bool>,
}

/// [`edit_with`] that keeps what [`OptionalEdit`] can.
///
/// # Errors
///
/// As [`edit_with`].
pub async fn edit(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    edit: IssueEdit<'_>,
    locale: Locale,
) -> Result<Cas> {
    edit_with(state, target, viewer, number, edit, OptionalEdit::default(), locale).await
}

/// One combined edit: title, body, labels, assignees, milestone, priority
/// and kind all change together in a single get-etag/mutate/CAS-put. A
/// priority or kind must be in the repo's effective set unless it is the
/// one the issue already holds, a new kind must also fit between the issue's
/// parent and children (`levels`), and a closed milestone is refused unless it
/// is the one the issue already holds. Every label in
/// `edit.labels_csv` must already exist in `target`'s label vocabulary
/// (checked via `state.core.repo_labels`, no longer a direct `RepoConfig`
/// read now that tracker is out-of-process), every assignee `edit.assignees_csv`
/// adds must name an account holding a grant on `target`
/// (`state.core.can_be_assigned`, an unknown account and one without a grant
/// fail alike) — the first one that doesn't bails with an error naming only
/// what was typed, before anything is written. Assignees the issue already
/// holds are kept without the check, so a revoked grant doesn't block later
/// edits.
///
/// `more` joins the same write. A new parent is
/// held to what [`edit_relations`] holds it to, with the kind this edit leaves
/// the issue with, and one that `viewer` may not see is kept when they clear it:
/// as far as they know there is none.
///
/// # Errors
///
/// [`DomainError::NotFound`] if `number` doesn't exist or `viewer` may not see
/// it, and [`DomainError::Conflict`] when `edit.expected_version` is set and is
/// not the issue's current version. [`DomainError::Forbidden`] for a viewer who
/// doesn't see every confidential issue and would mark this one, take its mark
/// off or change who is assigned to it while it is marked. Taking it off also takes
/// the version, or it is [`DomainError::Invalid`], and is a conflict if anything was
/// added to the thread since. [`DomainError::Invalid`] and [`DomainError::ReaderFloor`]
/// for a time estimate as in [`change`].
pub async fn edit_with(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    edit: IssueEdit<'_>,
    more: OptionalEdit,
    locale: Locale,
) -> Result<Cas> {
    let title = validate_issue_title(edit.title)?;
    validate_body(edit.body)?;
    if let Some(minutes) = more.time_estimate.and_then(TimeEstimateChange::minutes) {
        change::check_time_estimate(minutes, locale)?;
    }

    let requested_labels: Vec<&str> = edit
        .labels_csv
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .collect();
    let requested_assignees: Vec<&str> = edit
        .assignees_csv
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .collect();
    check_counts(requested_labels.len(), requested_assignees.len())?;
    let labels = known_labels(state, target, requested_labels.into_iter(), locale).await?;

    let requested_milestone = match edit.milestone {
        Some(number) => Some(find_milestone(state, target, number, locale).await?),
        None => None,
    };

    let (issue, etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, viewer, number).await?;
    let Some(mut issue) = issue else {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    };
    check_issue_version(state, target, viewer, &issue, edit.expected_version, locale).await?;
    let mut assignees = Vec::with_capacity(requested_assignees.len());
    for username in requested_assignees {
        if !issue.assignees.iter().any(|a| a == username)
            && !state.core.can_be_assigned(target.uid.as_str(), username).await?
        {
            bail!(DomainError::Invalid(i18n::invalid_assignee(locale, username)));
        }
        assignees.push(username.to_string());
    }
    // An issue already on a closed milestone keeps it through unrelated
    // edits: only moving an issue onto one is refused.
    if let Some(milestone) = requested_milestone
        && milestone.status == MilestoneStatus::Closed
        && issue.milestone != Some(milestone.number)
    {
        bail!(DomainError::Invalid(i18n::milestone_closed(locale, milestone.number)));
    }
    let change = match more.parent {
        Some(asked) => relations::parent_change(state, target, viewer, &issue, asked.parent()).await?,
        None => None,
    };
    let parent = change.map_or(issue.parent, ParentChange::parent);
    let new_parent = match change.and_then(ParentChange::parent) {
        Some(parent) => Some(relations::check_new_parent(state, target, viewer, number, parent, locale).await?),
        None => None,
    };
    let (priority, kind) = validate_fields(state, target, viewer, edit.fields, Some((&issue, parent)), locale).await?;
    let before = issue.clone();
    issue.title = title;
    issue.body = edit.body.to_string();
    issue.labels = labels;
    issue.assignees = assignees;
    issue.milestone = edit.milestone;
    issue.priority = priority;
    issue.kind = kind;
    issue.parent = parent;
    if let Some(estimate) = more.time_estimate {
        issue.time_estimate = estimate.minutes();
    }
    if let Some(confidential) = more.confidential {
        issue.confidential = confidential;
    }
    if let Some(parent) = &new_parent {
        levels::check_new_parent(state, target, &issue, parent, locale).await?;
    }
    let edit = write::Edit {
        viewer,
        actor: edit.actor,
        before: &before,
        etag: etag.as_deref(),
        confirmed: edit.expected_version,
    };
    write::write(state, target, edit, issue, locale).await
}
