//! Every mutation of a [`crate::storage::issues::IssueMeta`] goes through
//! here — transport-agnostic, `anyhow::Result`, no CSRF/session/audit
//! concerns, those stay in `webui::repo::issues`.
//!
//! Unlike a pull request, an issue has no merge/diff/shadow-ref machinery —
//! it's just a title, a markdown body, a status, labels, and assignees.

use crate::domain::DomainError;
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueComment, IssueMeta, IssueStatus};
use crate::storage::milestones::{self, MilestoneStatus};
use anyhow::{Context, Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::{IssueFieldIdsInUse, WorkflowState};
use s3db::Cas;
use std::collections::BTreeSet;

mod change;
mod index;
mod mentions;
mod relations;

pub use change::{IssueChange, change};
pub use mentions::merge_request_mentions;
pub use relations::{IssueRef, IssueRefs, IssueRelations, RelationsEdit, edit_relations, relations};

/// Duplicated from `gitquarry_core::validate::validate_issue_title` — a
/// small, pure text check, not worth a shared crate for it.
const MAX_ISSUE_TITLE_LEN: usize = 256;

fn validate_issue_title(title: &str) -> Result<String> {
    let title = title.trim();
    if title.is_empty() || title.len() > MAX_ISSUE_TITLE_LEN {
        bail!(DomainError::Invalid(format!(
            "empty or too-long issue title (max {MAX_ISSUE_TITLE_LEN} bytes)"
        )));
    }
    if title.contains(|c: char| c.is_control()) {
        bail!(DomainError::Invalid(
            "invalid issue title (control characters)".to_string()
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

/// Every label renders on the issue page, and past a few dozen on one issue
/// they stop sorting anything.
const MAX_LABELS: usize = 32;

/// Each assignee costs a round trip to core (`user_exists`) before anything
/// is written, so the cap also bounds how many calls one edit can make.
const MAX_ASSIGNEES: usize = 16;

/// Duplicated from `gitquarry_core::domain::pull_request::closing_issue_numbers`
/// — a small, pure text-parsing function, no I/O, not worth a shared crate
/// (same reasoning `gitquarry-graph-validate`'s design explicitly *rejected*
/// for the DFS cycle check, which is non-trivial enough to justify a crate —
/// this doesn't clear that bar).
const CLOSING_KEYWORDS: &[&str] = &[
    "closes", "closed", "close", "fixes", "fixed", "fix", "resolves", "resolved", "resolve",
];

/// Only `#N` follows a keyword here: `closes !N` names a merge request, which
/// a merge never closes, so it is ignored rather than read as issue N.
fn closing_issue_numbers(text: &str) -> Vec<u64> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut numbers = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let starts_word = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if starts_word && let Some(keyword) = CLOSING_KEYWORDS.iter().find(|k| lower[i..].starts_with(**k)) {
            let after_keyword = i + keyword.len();
            if bytes.get(after_keyword).is_none_or(|b| !b.is_ascii_alphanumeric()) {
                let mut j = after_keyword;
                while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b':') {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'#') {
                    let mut k = j + 1;
                    while k < bytes.len() && bytes[k].is_ascii_digit() {
                        k += 1;
                    }
                    if k > j + 1 {
                        if let Ok(number) = lower[j + 1..k].parse::<u64>() {
                            numbers.push(number);
                        }
                        i = k;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    numbers.sort_unstable();
    numbers.dedup();
    numbers
}

/// An issue's priority and kind ids, each `None` for unset. Every `Some` id
/// must be in the repo's effective set (`RepoConfig.issue_priorities`/
/// `issue_kinds`, defaults applied) when written.
#[derive(Default, Clone, Copy)]
pub struct IssueFields<'a> {
    pub priority: Option<&'a str>,
    pub kind: Option<&'a str>,
}

/// Owned, validated [`IssueFields`]. An id equal to the one the issue
/// already holds (`current`) passes unchecked, so an issue whose priority or
/// kind was removed from the set can still be edited without touching it.
/// Asks core for the sets only when there is an id to check.
async fn validate_fields(
    state: &TrackerState,
    target: &TrackerTarget,
    fields: IssueFields<'_>,
    current: IssueFields<'_>,
    locale: Locale,
) -> Result<(Option<String>, Option<String>)> {
    let priority = fields.priority.filter(|id| current.priority != Some(*id));
    let kind = fields.kind.filter(|id| current.kind != Some(*id));
    if priority.is_some() || kind.is_some() {
        let choices = state.core.issue_fields(target.uid.as_str()).await?;
        if let Some(id) = priority
            && !choices.priorities.iter().any(|c| c.id == id)
        {
            bail!(DomainError::Invalid(i18n::unknown_priority(locale, id)));
        }
        if let Some(id) = kind
            && !choices.kinds.iter().any(|c| c.id == id)
        {
            bail!(DomainError::Invalid(i18n::unknown_kind(locale, id)));
        }
    }
    Ok((fields.priority.map(str::to_string), fields.kind.map(str::to_string)))
}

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

/// # Errors
///
/// An invalid title or body, a priority or kind id outside the repo's
/// effective sets (nothing is written then), or a failed core or storage call.
pub async fn create_with_fields(
    state: &TrackerState,
    target: &TrackerTarget,
    title: &str,
    body: &str,
    author: &str,
    fields: IssueFields<'_>,
    locale: Locale,
) -> Result<IssueMeta> {
    let title = validate_issue_title(title)?;
    validate_body(body)?;
    let (priority, kind) = validate_fields(state, target, fields, IssueFields::default(), locale).await?;
    let states = workflow_states(state, target).await?;
    let initial = first_state(&states, false)?;
    let number = issues::next_issue_number(state.backend.as_ref(), &state.cipher, &target.uid).await?;
    let stamp = now_stamp();
    let mut issue = IssueMeta {
        number,
        title,
        body: body.to_string(),
        author: author.to_string(),
        priority,
        kind,
        created_at: stamp.clone(),
        updated_at: stamp,
        ..IssueMeta::default()
    };
    issue.set_state(initial);
    // An issue that names no other one needs no entry: a reader takes a
    // missing entry as empty facts.
    let indexed = !index::own_links(&issue).is_empty();
    let marker = if indexed {
        index::begin(state, target).await
    } else {
        None
    };
    let cas = issues::put_issue(state.backend.as_ref(), &state.cipher, &target.uid, &issue, None).await;
    if indexed {
        index::finish(state, target, marker, &[number]).await;
    }
    let cas = cas?;
    if cas != Cas::Ok {
        bail!("issue number collision — the counter is supposed to guarantee this never happens");
    }
    state
        .core
        .push_event(&gitquarry_wire::tracker::TrackerEvent {
            repo_uid: target.uid.clone(),
            kind: gitquarry_wire::tracker::TrackerEventKind::IssueOpened { number: issue.number },
        })
        .await;
    Ok(issue)
}

pub async fn get(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<Option<IssueMeta>> {
    let (issue, _etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
    Ok(issue)
}

/// The issues among `numbers` that exist, in the order asked for, each read
/// on its own rather than by scanning the repo.
pub async fn get_many(state: &TrackerState, target: &TrackerTarget, numbers: &[u64]) -> Result<Vec<IssueMeta>> {
    issues::get_issues(state.backend.as_ref(), &state.cipher, &target.uid, numbers).await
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

/// Every issue on `target`, newest-first, optionally narrowed to one status.
pub async fn list(
    state: &TrackerState,
    target: &TrackerTarget,
    status_filter: Option<IssueStatus>,
) -> Result<Vec<IssueMeta>> {
    let mut issues = issues::list_issues(&state.backend, &state.cipher, &target.uid).await?;
    if let Some(status) = status_filter {
        let states = workflow_states(state, target).await?;
        issues.retain(|issue| issue.status(&states) == status);
    }
    Ok(issues)
}

/// Every state id at least one issue on `target` is in, open or closed —
/// what core's workflow settings check before deleting a state or flipping
/// its `terminal` flag. A full scan (one get and decrypt per issue, run in
/// parallel by `list_issues`): there is no per-state index, and it only runs
/// when someone saves the workflow. An issue that fails to read is skipped,
/// as in every listing; if it was the only one using a state, that state can
/// be deleted under it and the issue then reads as open.
pub async fn state_ids_in_use(state: &TrackerState, target: &TrackerTarget) -> Result<BTreeSet<String>> {
    Ok(issues::list_issues(&state.backend, &state.cipher, &target.uid)
        .await?
        .iter()
        .map(|issue| issue.state_id().to_string())
        .collect())
}

/// Every priority and kind id at least one issue on `target` holds, open or
/// closed — what core's settings check before dropping an entry. Same full
/// scan and same skip-what-fails-to-read tolerance as [`state_ids_in_use`].
pub async fn field_ids_in_use(state: &TrackerState, target: &TrackerTarget) -> Result<IssueFieldIdsInUse> {
    let mut in_use = IssueFieldIdsInUse::default();
    for issue in issues::list_issues(&state.backend, &state.cipher, &target.uid).await? {
        in_use.priorities.extend(issue.priority);
        in_use.kinds.extend(issue.kind);
    }
    Ok(in_use)
}

/// Bundled so [`edit`] doesn't cross clippy's `too_many_arguments`.
/// `labels_csv`/`assignees_csv` are comma-separated free text.
pub struct IssueEdit<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub labels_csv: &'a str,
    pub assignees_csv: &'a str,
    /// `None` clears the milestone; `Some(number)` must resolve to a real
    /// milestone on `target`.
    pub milestone: Option<u64>,
    /// Replaced whole like the fields above: `None` clears each one.
    pub fields: IssueFields<'a>,
}

/// One combined edit: title, body, labels, assignees, milestone, priority
/// and kind all change together in a single get-etag/mutate/CAS-put. A
/// priority or kind must be in the repo's effective set unless it is the
/// one the issue already holds, and a closed milestone is refused unless it
/// is the one the issue already holds. Every label in
/// `edit.labels_csv` must already exist in `target`'s label vocabulary
/// (checked via `state.core.repo_labels`, no longer a direct `RepoConfig`
/// read now that tracker is out-of-process), every assignee in
/// `edit.assignees_csv` must resolve to a real user (`state.core.user_exists`,
/// no longer a direct `access::get_user` call) — the first one that doesn't
/// bails with a clear error naming it, before anything is written.
pub async fn edit(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    edit: IssueEdit<'_>,
    locale: Locale,
) -> Result<Cas> {
    let title = validate_issue_title(edit.title)?;
    validate_body(edit.body)?;

    let requested_labels: Vec<&str> = edit
        .labels_csv
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .collect();
    if requested_labels.len() > MAX_LABELS {
        bail!(DomainError::Invalid(format!("too many labels (max {MAX_LABELS})")));
    }
    let requested_assignees: Vec<&str> = edit
        .assignees_csv
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .collect();
    if requested_assignees.len() > MAX_ASSIGNEES {
        bail!(DomainError::Invalid(format!(
            "too many assignees (max {MAX_ASSIGNEES})"
        )));
    }
    let mut labels = Vec::new();
    if !requested_labels.is_empty() {
        // Only fetched when there's actually something to validate against
        // — unlike the in-process `target.remote.get_repo_config()` read
        // this replaced, this is a real network round trip now.
        let known_labels = state.core.repo_labels(target.uid.as_str()).await?;
        let known_labels: std::collections::BTreeSet<&str> = known_labels.iter().map(String::as_str).collect();
        for name in requested_labels {
            if !known_labels.contains(name) {
                bail!(DomainError::Invalid(i18n::unknown_label(locale, name)));
            }
            labels.push(name.to_string());
        }
    }

    let mut assignees = Vec::with_capacity(requested_assignees.len());
    for username in requested_assignees {
        if !state.core.user_exists(username).await? {
            bail!(DomainError::Invalid(i18n::unknown_assignee(locale, username)));
        }
        assignees.push(username.to_string());
    }

    let requested_milestone = match edit.milestone {
        Some(milestone_number) => {
            let (milestone, _etag) =
                milestones::get_milestone(state.backend.as_ref(), &state.cipher, &target.uid, milestone_number).await?;
            let Some(milestone) = milestone else {
                bail!(DomainError::Invalid(i18n::milestone_not_found(
                    locale,
                    milestone_number
                )));
            };
            Some(milestone)
        }
        None => None,
    };

    let (issue, etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
    let Some(mut issue) = issue else {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    };
    // An issue already on a closed milestone keeps it through unrelated
    // edits: only moving an issue onto one is refused.
    if let Some(milestone) = requested_milestone
        && milestone.status == MilestoneStatus::Closed
        && issue.milestone != Some(milestone.number)
    {
        bail!(DomainError::Invalid(i18n::milestone_closed(locale, milestone.number)));
    }
    let current = IssueFields {
        priority: issue.priority.as_deref(),
        kind: issue.kind.as_deref(),
    };
    let (priority, kind) = validate_fields(state, target, edit.fields, current, locale).await?;
    let indexed_before = index::own_links(&issue);
    let old_milestone = issue.milestone;
    let was_open = if old_milestone == edit.milestone {
        None
    } else {
        Some(issue.is_open(&workflow_states(state, target).await?))
    };
    issue.title = title;
    issue.body = edit.body.to_string();
    issue.labels = labels;
    issue.assignees = assignees;
    issue.milestone = edit.milestone;
    issue.priority = priority;
    issue.kind = kind;
    issue.updated_at = now_stamp();
    let indexed = index::own_links(&issue) != indexed_before;
    let marker = if indexed {
        index::begin(state, target).await
    } else {
        None
    };
    let cas = issues::put_issue(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &issue,
        etag.as_deref(),
    )
    .await;
    if indexed {
        index::finish(state, target, marker, &[number]).await;
    }
    let cas = cas?;
    // Only once the reassignment itself actually landed — a `Cas::Conflict`
    // means this edit never happened, so the milestone counts must stay
    // exactly as they were.
    if cas == Cas::Ok
        && let Some(was_open) = was_open
    {
        move_milestone_counts(state, target, was_open, old_milestone, edit.milestone).await;
    }
    Ok(cas)
}

/// Moves one issue's weight in the milestone counters from `old` to `new`,
/// after a write that reassigned it has landed.
async fn move_milestone_counts(
    state: &TrackerState,
    target: &TrackerTarget,
    was_open: bool,
    old: Option<u64>,
    new: Option<u64>,
) {
    let (open_delta, closed_delta) = if was_open { (-1, 0) } else { (0, -1) };
    if let Some(old) = old {
        crate::domain::milestone::bump_counts(state, target, old, open_delta, closed_delta).await;
    }
    if let Some(new) = new {
        crate::domain::milestone::bump_counts(state, target, new, -open_delta, -closed_delta).await;
    }
}

/// Moves `number` to `to_state`, any state to any other (no transition
/// graph in this version). `Err` if `to_state` isn't in the repo's workflow,
/// `number` doesn't exist, or it is already in that state. Milestone
/// counters move, and `IssueClosed` (entering a terminal state) or
/// `IssueReopened` (leaving one) is pushed, only when the move crosses
/// between a non-terminal and a terminal state.
pub async fn transition(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    to_state: &str,
    locale: Locale,
) -> Result<Cas> {
    let states = workflow_states(state, target).await?;
    let Some(to) = states.iter().find(|s| s.id == to_state) else {
        bail!(DomainError::Invalid(i18n::unknown_workflow_state(locale, to_state)));
    };
    move_to(&Move {
        state,
        target,
        number,
        states: &states,
        to,
        required: None,
        actor: None,
        locale,
    })
    .await
}

/// `required`: the derived status the issue must be in first — `close` and
/// `reopen` refuse an issue that already is what they would make it, even
/// in another state of the same kind.
/// The who/what `move_to` needs beyond the target state itself.
struct Move<'a> {
    state: &'a TrackerState,
    target: &'a TrackerTarget,
    number: u64,
    states: &'a [WorkflowState],
    to: &'a WorkflowState,
    required: Option<IssueStatus>,
    /// The actor to record on a close; `None` from reopen, which clears it.
    actor: Option<&'a str>,
    locale: Locale,
}

/// Moves an issue to `to`, recording who did it: a terminal state stamps
/// `closed_by`/`closed_at`, leaving one clears them again.
async fn move_to(move_: &Move<'_>) -> Result<Cas> {
    let Move {
        state,
        target,
        number,
        states,
        to,
        required,
        actor,
        locale,
    } = *move_;
    let (issue, etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
    let Some(mut issue) = issue else {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    };
    if required.is_some_and(|r| issue.status(states) != r) || issue.state_id() == to.id {
        bail!(DomainError::Invalid(i18n::issue_wrong_status(locale)));
    }
    let was_open = issue.is_open(states);
    let milestone = issue.milestone;
    issue.set_state(to);
    if to.terminal && was_open {
        issue.closed_by = actor.map(str::to_string);
        issue.closed_at = Some(now_stamp());
    } else if !to.terminal && issue.closed_at.is_some() {
        issue.closed_by = None;
        issue.closed_at = None;
    }
    issue.updated_at = now_stamp();
    let cas = issues::put_issue(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &issue,
        etag.as_deref(),
    )
    .await?;
    if cas != Cas::Ok || was_open != to.terminal {
        return Ok(cas);
    }
    if let Some(milestone) = milestone {
        let (open_delta, closed_delta) = if to.terminal { (-1, 1) } else { (1, -1) };
        crate::domain::milestone::bump_counts(state, target, milestone, open_delta, closed_delta).await;
    }
    let kind = if to.terminal {
        gitquarry_wire::tracker::TrackerEventKind::IssueClosed { number }
    } else {
        gitquarry_wire::tracker::TrackerEventKind::IssueReopened { number }
    };
    state
        .core
        .push_event(&gitquarry_wire::tracker::TrackerEvent {
            repo_uid: target.uid.clone(),
            kind,
        })
        .await;
    Ok(cas)
}

/// Moves an open issue to the repo's first terminal state, recording `actor`
/// (a username, or `!N` for the auto-close a merged MR triggered) as who
/// closed it and when.
pub async fn close(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    actor: &str,
    locale: Locale,
) -> Result<Cas> {
    let states = workflow_states(state, target).await?;
    let to = first_state(&states, true)?;
    move_to(&Move {
        state,
        target,
        number,
        states: &states,
        to,
        required: Some(IssueStatus::Open),
        actor: Some(actor),
        locale,
    })
    .await
}

/// Moves a closed issue to the repo's first non-terminal state, clearing the
/// recorded closer — the issue is open again, nobody closed it.
pub async fn reopen(state: &TrackerState, target: &TrackerTarget, number: u64, locale: Locale) -> Result<Cas> {
    let states = workflow_states(state, target).await?;
    let to = first_state(&states, false)?;
    move_to(&Move {
        state,
        target,
        number,
        states: &states,
        to,
        required: Some(IssueStatus::Closed),
        actor: None,
        locale,
    })
    .await
}

/// The MR merge handler retries a conflicted auto-close this many times
/// before warning and giving up — same bound spirit as
/// `issues::COUNTER_MAX_RETRIES`.
const CLOSE_MAX_RETRIES: u32 = 4;

/// The `POST /_internal/tracker/merge-request-merged` handler's own logic —
/// what used to be a `RepoEvent::MergeRequest{action: Merged}` in-process bus
/// consumer before the binary split, now a pushed notification instead
/// (core's push already carries `title`/`description`, no round trip back
/// needed to fetch them). Best-effort per number, same tolerance the
/// in-process version already had: a nonexistent or already-closed issue
/// number is silently skipped, since the merge that triggered this already
/// succeeded.
pub async fn close_referenced_by_merge_request(
    state: &TrackerState,
    target: &TrackerTarget,
    mr_number: u64,
    title: &str,
    description: &str,
    locale: Locale,
) -> Result<()> {
    // The merged MR already happened; losing the auto-close to a racing
    // editor is worth one bounded CAS retry, and a warning when even
    // that fails so the issue doesn't sit open unnoticed.
    for issue_number in closing_issue_numbers(&format!("{title} {description}")) {
        for attempt in 1..=CLOSE_MAX_RETRIES {
            match close(state, target, issue_number, &format!("!{mr_number}"), locale).await {
                Ok(Cas::Ok) => {
                    // A system comment records what closed the issue even
                    // if the merge itself was pruned later; best-effort —
                    // the close already landed.
                    let body = i18n::issue_closed_by_merge_request(locale, mr_number);
                    if let Err(err) =
                        add_comment(state, target, issue_number, &format!("!{mr_number}"), &body, locale).await
                    {
                        tracing::warn!(repo = %target.uid, issue = issue_number,
                            "could not leave the closing comment for MR !{mr_number}: {err:#}");
                    }
                    break;
                }
                Err(err) if err.is::<DomainError>() => {
                    // Same tolerance the handler documents: a closed or
                    // missing issue number is skipped, not retried.
                    tracing::debug!(repo = %target.uid, issue = issue_number, "%err");
                    break;
                }
                _ if attempt < CLOSE_MAX_RETRIES => crate::storage::cas_retry_backoff(attempt).await,
                _ => {
                    tracing::warn!(repo = %target.uid, issue = issue_number,
                        "auto-close of #{issue_number} after a merged MR gave up after {CLOSE_MAX_RETRIES} attempts");
                }
            }
        }
    }
    Ok(())
}

/// `Err` if `number` doesn't exist — a comment can't be left on an issue
/// that was never created.
pub async fn add_comment(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    author: &str,
    body: &str,
    locale: Locale,
) -> Result<()> {
    validate_body(body)?;
    if get(state, target, number).await?.is_none() {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    }
    let comment = IssueComment {
        author: author.to_string(),
        body: body.to_string(),
        created_at: now_stamp(),
    };
    issues::add_issue_comment(state.backend.as_ref(), &state.cipher, &target.uid, number, &comment).await
}

/// Oldest first, each paired with the storage key `edit_comment`/
/// `delete_comment` need to target it.
pub async fn list_comments(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
) -> Result<Vec<(String, IssueComment)>> {
    issues::list_issue_comments(&state.backend, &state.cipher, &target.uid, number).await
}

/// `Err` if `comment_id` doesn't exist or `actor` isn't the comment's own
/// author — author-only, no `Developer`+ override.
pub async fn edit_comment(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    comment_id: &str,
    actor: &str,
    body: &str,
    locale: Locale,
) -> Result<Cas> {
    validate_body(body)?;
    let (comment, etag) =
        issues::get_issue_comment(state.backend.as_ref(), &state.cipher, &target.uid, number, comment_id).await?;
    let Some(mut comment) = comment else {
        bail!(DomainError::NotFound(format!(
            "comment {comment_id} not found on issue #{number}"
        )));
    };
    if comment.author != actor {
        bail!(DomainError::Forbidden(i18n::not_comment_author(locale)));
    }
    comment.body = body.to_string();
    issues::put_issue_comment(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        number,
        comment_id,
        &comment,
        etag.as_deref(),
    )
    .await
}

/// Same author-only bar as [`edit_comment`] — *unless* `is_moderator` (the
/// caller's own permission check, resolved in `webui` before this is ever
/// called). Deliberately delete-only: [`edit_comment`] stays strictly
/// author-only, no override.
pub async fn delete_comment(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    comment_id: &str,
    actor: &str,
    is_moderator: bool,
    locale: Locale,
) -> Result<()> {
    let (comment, _etag) =
        issues::get_issue_comment(state.backend.as_ref(), &state.cipher, &target.uid, number, comment_id).await?;
    let Some(comment) = comment else {
        bail!(DomainError::NotFound(format!(
            "comment {comment_id} not found on issue #{number}"
        )));
    };
    if comment.author != actor && !is_moderator {
        bail!(DomainError::Forbidden(i18n::not_comment_author(locale)));
    }
    issues::delete_issue_comment(state.backend.as_ref(), &state.cipher, &target.uid, number, comment_id).await;
    Ok(())
}
