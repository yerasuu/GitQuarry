//! The per-milestone issue counters: incremental maintenance on every issue
//! move, and recomputation from the issues themselves to heal drift.
//!
//! Only issues can be assigned to a milestone (`IssueMeta::milestone`); a
//! merge request has no such field, so it never enters a count.
//!
//! What is stored counts the public issues alone: it is answered to anybody. The
//! confidential ones that a viewer may see are added to their answer by
//! [`reconcile`].

use crate::domain::issue;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueMeta};
use crate::storage::milestones::{self, MilestoneMeta};
use anyhow::Result;
use gitquarry_wire::tracker::{Viewer, WorkflowState};
use gitquarry_wire::without_contents;
use s3db::Cas;
use std::collections::HashMap;

/// Same retry bound as `milestones::COUNTER_MAX_RETRIES`.
const COUNTS_MAX_RETRIES: u32 = 8;

/// Best-effort read/modify/CAS-write against `number`'s own
/// `open_issues`/`closed_issues`. Deltas are signed so one call can express
/// a move between buckets, clamped at zero. A no-op, not an error, if
/// `number` doesn't resolve. A CAS conflict is retried with backoff, since
/// two issues moving at once is the normal way to hit one; after
/// [`COUNTS_MAX_RETRIES`] the update is dropped with a warning and the next
/// [`reconcile`] repairs it.
pub async fn bump_counts(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    open_delta: i32,
    closed_delta: i32,
) {
    for attempt in 1..=COUNTS_MAX_RETRIES {
        let (mut milestone, etag) = match milestones::get_milestone(
            state.backend.as_ref(),
            &state.cipher,
            &target.uid,
            number,
        )
        .await
        {
            Ok((Some(milestone), etag)) => (milestone, etag),
            Ok((None, _)) => return,
            Err(e) => {
                tracing::warn!(target: "gitquarry_tracker::milestone", number, error = %without_contents(&e), "couldn't read a milestone to update its counts");
                return;
            }
        };
        milestone.open_issues = (i64::from(milestone.open_issues) + i64::from(open_delta)).max(0) as u32;
        milestone.closed_issues = (i64::from(milestone.closed_issues) + i64::from(closed_delta)).max(0) as u32;
        match milestones::put_milestone(
            state.backend.as_ref(),
            &state.cipher,
            &target.uid,
            &milestone,
            etag.as_deref(),
        )
        .await
        {
            Ok(Cas::Ok) => return,
            Ok(Cas::Conflict) if attempt < COUNTS_MAX_RETRIES => crate::storage::cas_retry_backoff(attempt).await,
            Ok(Cas::Conflict) => {}
            Err(e) => {
                tracing::warn!(target: "gitquarry_tracker::milestone", number, error = %without_contents(&e), "couldn't write a milestone's counts");
                return;
            }
        }
    }
    tracing::warn!(target: "gitquarry_tracker::milestone", number, attempts = COUNTS_MAX_RETRIES, "gave up updating a milestone's counts after CAS conflicts");
}

/// The milestone whose stored counters `issue` is in, and whether as an open
/// one. A confidential issue is in none.
pub fn counted_in(issue: &IssueMeta, states: &[WorkflowState]) -> Option<(u64, bool)> {
    let number = issue.milestone.filter(|_| !issue.confidential)?;
    Some((number, issue.is_open(states)))
}

/// Moves one issue in the stored counters after a write to it has landed: what
/// [`counted_in`] said of it before, `None` for a new one, and says now.
/// Whatever changes an issue's milestone, its state or whether it is
/// confidential has to call it. Best-effort, as [`bump_counts`].
pub async fn move_counts(
    state: &TrackerState,
    target: &TrackerTarget,
    from: Option<(u64, bool)>,
    to: Option<(u64, bool)>,
) {
    if from == to {
        return;
    }
    let deltas = |open: bool, by: i32| if open { (by, 0) } else { (0, by) };
    match (from, to) {
        // In one write, so that no reader finds the issue counted twice or not
        // at all.
        (Some((from, _)), Some((to, open))) if from == to => {
            let by = if open { 1 } else { -1 };
            bump_counts(state, target, to, by, -by).await;
        }
        (from, to) => {
            if let Some((number, open)) = from {
                let (open, closed) = deltas(open, -1);
                bump_counts(state, target, number, open, closed).await;
            }
            if let Some((number, open)) = to {
                let (open, closed) = deltas(open, 1);
                bump_counts(state, target, number, open, closed).await;
            }
        }
    }
}

/// `(open, closed)` per milestone number, derived from the workflow state of
/// each of `issues`. A milestone none of them points at is absent.
fn tally<'a>(issues: impl Iterator<Item = &'a IssueMeta>, states: &[WorkflowState]) -> HashMap<u64, (u32, u32)> {
    let mut tally = HashMap::new();
    for issue in issues {
        let Some(number) = issue.milestone else { continue };
        let (open, closed) = tally.entry(number).or_insert((0u32, 0u32));
        if issue.is_open(states) {
            *open += 1;
        } else {
            *closed += 1;
        }
    }
    tally
}

/// Overwrites `number`'s counters with `(open, closed)`. The values are
/// absolute, so a conflict just re-reads and writes them again.
async fn store_counts(state: &TrackerState, target: &TrackerTarget, number: u64, open: u32, closed: u32) -> Result<()> {
    for attempt in 1..=COUNTS_MAX_RETRIES {
        let (Some(mut milestone), etag) =
            milestones::get_milestone(state.backend.as_ref(), &state.cipher, &target.uid, number).await?
        else {
            return Ok(());
        };
        if (milestone.open_issues, milestone.closed_issues) == (open, closed) {
            return Ok(());
        }
        milestone.open_issues = open;
        milestone.closed_issues = closed;
        let cas = milestones::put_milestone(
            state.backend.as_ref(),
            &state.cipher,
            &target.uid,
            &milestone,
            etag.as_deref(),
        )
        .await?;
        if cas == Cas::Ok {
            return Ok(());
        }
        if attempt < COUNTS_MAX_RETRIES {
            crate::storage::cas_retry_backoff(attempt).await;
        }
    }
    anyhow::bail!("too many CAS conflicts storing a milestone's counts (giving up after {COUNTS_MAX_RETRIES} attempts)")
}

/// Recomputes `number`'s counters from the public issues that point at it and
/// stores them. `None` if the milestone doesn't exist.
///
/// # Errors
///
/// A failed core, read or write call, or CAS conflicts past the retry bound.
pub async fn recount(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<Option<MilestoneMeta>> {
    let (milestone, _etag) =
        milestones::get_milestone(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
    let Some(mut milestone) = milestone else {
        return Ok(None);
    };
    let issues = issues::list_issues_unfiltered(&state.backend, &state.cipher, &target.uid).await?;
    let states = issue::workflow_states(state, target).await?;
    let (open, closed) = tally(issues.iter().filter(|issue| !issue.confidential), &states)
        .get(&number)
        .copied()
        .unwrap_or_default();
    store_counts(state, target, number, open, closed).await?;
    milestone.open_issues = open;
    milestone.closed_issues = closed;
    Ok(Some(milestone))
}

/// How far the issues given to [`reconcile`] can be relied on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssuesRead {
    /// Every issue of the repo, read for this very call.
    Fresh,
    /// Every one, but maybe as they were a moment ago.
    Kept,
    /// Some couldn't be read.
    Partial,
}

/// Replaces the counters of `milestones` with those for an answer to `viewer`:
/// the public issues among `issues`, and the confidential ones they may see. Read
/// `milestones` before `issues`: the other way round an issue moving in between
/// is already in the stored counter and gets overwritten with the older count.
///
/// From [`IssuesRead::Partial`] the stored counters stand for the public issues,
/// since the ones left out may be in them. Only from [`IssuesRead::Fresh`] are the
/// public counts that disagreed written back: an older listing would undo the
/// update of an issue that moved since. The write is best-effort, and the view
/// never fails over it or over the repo's workflow being unreadable, which leaves
/// the counters as they are. An issue moving between the read and the write
/// can leave the stored value one off until a later call that writes.
pub async fn reconcile(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    milestones: &mut [MilestoneMeta],
    issues: &[IssueMeta],
    read: IssuesRead,
) {
    let states = match issue::workflow_states(state, target).await {
        Ok(states) => states,
        Err(e) => {
            tracing::warn!(target: "gitquarry_tracker::milestone", error = %without_contents(&e), "couldn't derive milestone counts, showing the stored ones");
            return;
        }
    };
    let public = tally(issues.iter().filter(|issue| !issue.confidential), &states);
    let confidential = issues
        .iter()
        .filter(|issue| issue.confidential && issue.visible_to(viewer));
    let confidential = tally(confidential, &states);
    for milestone in milestones {
        let (open, closed) = public.get(&milestone.number).copied().unwrap_or_default();
        if read != IssuesRead::Partial && (milestone.open_issues, milestone.closed_issues) != (open, closed) {
            milestone.open_issues = open;
            milestone.closed_issues = closed;
            if read == IssuesRead::Fresh
                && let Err(e) = store_counts(state, target, milestone.number, open, closed).await
            {
                tracing::warn!(target: "gitquarry_tracker::milestone", number = milestone.number, error = %without_contents(&e), "couldn't store the recomputed milestone counts");
            }
        }
        let (open, closed) = confidential.get(&milestone.number).copied().unwrap_or_default();
        milestone.open_issues = milestone.open_issues.saturating_add(open);
        milestone.closed_issues = milestone.closed_issues.saturating_add(closed);
    }
}
