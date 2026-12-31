//! State changes of an issue as a whole — moving it between the repo's
//! workflow states, with `close`/`reopen` as the shorthand pairs, and the
//! auto-close a merged merge request triggers.

use super::merge_links::closed_by_merging;
use super::{first_state, workflow_states};
use crate::domain::DomainError;
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_events::IssueEventKind;
use crate::storage::issues::{self, CloseReason, IssueStatus};
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::{Viewer, WorkflowState};
use s3db::Cas;

/// The words that make merging a merge request close issue `N` when its title
/// or description has one right before `#N`, ignoring case. A longer word comes
/// before any it starts with: [`closing_issue_numbers`] takes the first match.
const CLOSING_KEYWORDS: &[&str] = &[
    "closes", "closed", "close", "fixes", "fixed", "fix", "resolves", "resolved", "resolve",
];

/// Only `#N` follows a keyword here: `closes !N` names a merge request, which
/// a merge never closes, so it is ignored rather than read as issue N.
pub(super) fn closing_issue_numbers(text: &str) -> Vec<u64> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut numbers = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let starts_word = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if starts_word && let Some(keyword) = CLOSING_KEYWORDS.iter().find(|k| bytes[i..].starts_with(k.as_bytes())) {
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

/// Moves `number` to `to_state`, any state to any other (no transition
/// graph in this version). `Err` if `to_state` isn't in the repo's workflow,
/// `number` doesn't exist or `viewer` may not see it, or it is already in that
/// state. Milestone
/// counters move, and `IssueClosed` (entering a terminal state) or
/// `IssueReopened` (leaving one) is pushed, only when the move crosses
/// between a non-terminal and a terminal state. Every move is recorded on
/// the issue's event thread, and a move out of an open state records
/// `actor` as who closed the issue, as [`close`] does.
pub async fn transition(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    to_state: &str,
    actor: &str,
    locale: Locale,
) -> Result<Cas> {
    transition_for(state, target, Some(viewer), number, to_state, actor, locale).await
}

/// [`transition`] whoever asks, for the board, whose cards don't know a viewer.
pub(in crate::domain) async fn transition_unfiltered(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    to_state: &str,
    actor: &str,
    locale: Locale,
) -> Result<Cas> {
    transition_for(state, target, None, number, to_state, actor, locale).await
}

async fn transition_for(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: Option<&Viewer>,
    number: u64,
    to_state: &str,
    actor: &str,
    locale: Locale,
) -> Result<Cas> {
    let states = workflow_states(state, target).await?;
    let Some(to) = states.iter().find(|s| s.id == to_state) else {
        bail!(DomainError::Invalid(i18n::unknown_workflow_state(locale, to_state)));
    };
    move_to(&Move {
        state,
        target,
        viewer,
        number,
        states: &states,
        to,
        required: None,
        actor,
        merge_request: None,
        locale,
    })
    .await
}

/// The who/what `move_to` needs beyond the target state itself.
struct Move<'a> {
    state: &'a TrackerState,
    target: &'a TrackerTarget,
    /// Whom the issue has to be there for; `None` moves it whoever asks.
    viewer: Option<&'a Viewer>,
    number: u64,
    states: &'a [WorkflowState],
    to: &'a WorkflowState,
    /// The derived status the issue must be in first — `close` and `reopen`
    /// refuse an issue that already is what they would make it, even in
    /// another state of the same kind.
    required: Option<IssueStatus>,
    /// Who made the move: recorded as the event's actor, and as `closed_by`
    /// on a close by hand.
    actor: &'a str,
    /// Set when merging this merge request is what closes the issue; it is
    /// then `closed_by` (as `!N`) and the close reason.
    merge_request: Option<u64>,
    locale: Locale,
}

/// Moves an issue to `to`, recording who did it: a terminal state stamps
/// `closed_by`/`closed_at`/`close_reason`, leaving one clears them again.
async fn move_to(move_: &Move<'_>) -> Result<Cas> {
    let Move {
        state,
        target,
        viewer,
        number,
        states,
        to,
        required,
        actor,
        merge_request,
        locale,
    } = *move_;
    let (backend, cipher, uid) = (state.backend.as_ref(), &state.cipher, &target.uid);
    let (issue, etag) = match viewer {
        Some(viewer) => issues::get_issue(backend, cipher, uid, viewer, number).await?,
        None => issues::get_issue_unfiltered(backend, cipher, uid, number).await?,
    };
    let Some(mut issue) = issue else {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    };
    if required.is_some_and(|r| issue.status(states) != r) || issue.state_id() == to.id {
        bail!(DomainError::Invalid(i18n::issue_wrong_status(locale)));
    }
    let was_open = issue.is_open(states);
    let milestone = issue.milestone;
    let from = issue.state_id().to_string();
    issue.set_state(to);
    let event = match (was_open, to.terminal) {
        (true, true) => match merge_request {
            Some(number) => IssueEventKind::ClosedByMergeRequest { number },
            None => IssueEventKind::Closed { state: to.id.clone() },
        },
        (false, false) => IssueEventKind::Reopened { state: to.id.clone() },
        (true, false) | (false, true) => IssueEventKind::StateChanged {
            from,
            to: to.id.clone(),
        },
    };
    if to.terminal && was_open {
        issue.closed_by = match merge_request {
            Some(number) => Some(format!("!{number}")),
            None => Some(actor.to_string()),
        };
        issue.closed_at = Some(now_stamp());
        issue.close_reason = Some(match merge_request {
            Some(number) => CloseReason::MergeRequest { number },
            None => CloseReason::Manual,
        });
    } else if !to.terminal {
        issue.closed_by = None;
        issue.closed_at = None;
        issue.close_reason = None;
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
    if cas != Cas::Ok {
        return Ok(cas);
    }
    super::events::record(state, target, number, actor, vec![event]).await;
    if was_open != to.terminal {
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
/// as who closed it and when.
pub async fn close(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    actor: &str,
    locale: Locale,
) -> Result<Cas> {
    close_as(state, target, Some(viewer), number, actor, None, locale).await
}

async fn close_as(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: Option<&Viewer>,
    number: u64,
    actor: &str,
    merge_request: Option<u64>,
    locale: Locale,
) -> Result<Cas> {
    let states = workflow_states(state, target).await?;
    let to = first_state(&states, true)?;
    move_to(&Move {
        state,
        target,
        viewer,
        number,
        states: &states,
        to,
        required: Some(IssueStatus::Open),
        actor,
        merge_request,
        locale,
    })
    .await
}

/// Moves a closed issue to the repo's first non-terminal state, clearing the
/// recorded closer — the issue is open again, nobody closed it.
pub async fn reopen(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    actor: &str,
    locale: Locale,
) -> Result<Cas> {
    let states = workflow_states(state, target).await?;
    let to = first_state(&states, false)?;
    move_to(&Move {
        state,
        target,
        viewer: Some(viewer),
        number,
        states: &states,
        to,
        required: Some(IssueStatus::Closed),
        actor,
        merge_request: None,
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
/// needed to fetch them). It closes the issues of
/// [`closed_by_merging`]: the text's keywords and the merge request's links.
/// Best-effort per number, same tolerance the
/// in-process version already had: a nonexistent or already-closed issue
/// number is silently skipped, since the merge that triggered this already
/// succeeded. One that whoever merged may not see is closed all the same. What
/// closed the issue is recorded as a
/// [`IssueEventKind::ClosedByMergeRequest`] event and the close reason, not
/// as a comment; `actor`, who merged it, is the event's actor.
///
/// # Errors
///
/// The links can't be read, and nothing is closed.
pub async fn close_referenced_by_merge_request(
    state: &TrackerState,
    target: &TrackerTarget,
    mr_number: u64,
    title: &str,
    description: &str,
    actor: &str,
    locale: Locale,
) -> Result<()> {
    // The merged MR already happened; losing the auto-close to a racing
    // editor is worth one bounded CAS retry, and a warning when even
    // that fails so the issue doesn't sit open unnoticed.
    for issue_number in closed_by_merging(state, target, mr_number, title, description).await? {
        for attempt in 1..=CLOSE_MAX_RETRIES {
            match close_as(state, target, None, issue_number, actor, Some(mr_number), locale).await {
                Ok(Cas::Ok) => break,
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
