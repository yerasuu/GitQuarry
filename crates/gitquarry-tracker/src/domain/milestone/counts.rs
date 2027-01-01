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

/// Moves `issue` in the stored counters after a write to it has landed: what
/// [`counted_in`] said of it before, `None` for a new one, and says now.
/// Whatever changes an issue's milestone, its state or whether it is
/// confidential has to call it. Best-effort, as [`bump_counts`].
///
/// An issue that was marked confidential since that write is taken out again.
pub async fn move_counts(
    state: &TrackerState,
    target: &TrackerTarget,
    issue: u64,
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
    let Some((number, open)) = to else { return };
    // A mark that lands after this read recounts once it has, so it finds what
    // was added above.
    let now = issues::get_issue_unfiltered(state.backend.as_ref(), &state.cipher, &target.uid, issue).await;
    if matches!(now, Ok((Some(issue), _)) if !issue.confidential) {
        return;
    }
    if let Err(e) = recount(state, target, number).await {
        tracing::warn!(target: "gitquarry_tracker::milestone", number, error = %without_contents(&e), "couldn't recount a milestone, leaving out the issue that may be confidential");
        let (open, closed) = deltas(open, -1);
        bump_counts(state, target, number, open, closed).await;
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

/// A milestone with the counters that its public issues give it.
struct Derived {
    milestone: MilestoneMeta,
    /// Of the version read before the issues. Storing over a later one could undo
    /// what a mark made in between took out.
    etag: Option<String>,
    /// The stored counters were others.
    drifted: bool,
}

impl Derived {
    async fn store(&self, state: &TrackerState, target: &TrackerTarget) -> Result<Cas> {
        milestones::put_milestone(
            state.backend.as_ref(),
            &state.cipher,
            &target.uid,
            &self.milestone,
            self.etag.as_deref(),
        )
        .await
    }
}

/// Those of `numbers` that exist, each read before the one scan of the issues
/// that they are all counted from.
async fn derive(state: &TrackerState, target: &TrackerTarget, numbers: &[u64]) -> Result<Vec<Derived>> {
    let mut read = Vec::with_capacity(numbers.len());
    for &number in numbers {
        let (milestone, etag) =
            milestones::get_milestone(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
        read.extend(milestone.map(|milestone| (milestone, etag)));
    }
    if read.is_empty() {
        return Ok(Vec::new());
    }
    let issues = issues::list_issues_unfiltered(&state.backend, &state.cipher, &target.uid).await?;
    let states = issue::workflow_states(state, target).await?;
    let public = tally(issues.iter().filter(|issue| !issue.confidential), &states);
    let derived = read.into_iter().map(|(mut milestone, etag)| {
        let (open, closed) = public.get(&milestone.number).copied().unwrap_or_default();
        let drifted = (milestone.open_issues, milestone.closed_issues) != (open, closed);
        milestone.open_issues = open;
        milestone.closed_issues = closed;
        Derived {
            milestone,
            etag,
            drifted,
        }
    });
    Ok(derived.collect())
}

/// Recomputes `number`'s counters from the public issues that point at it and
/// stores them. `None` if the milestone doesn't exist.
///
/// It writes the milestone even if they were right: that makes the write of
/// anybody who counted the issues before this call fail, which is what whoever
/// has just marked one of them as confidential calls it for.
///
/// # Errors
///
/// A failed core, read or write call, or CAS conflicts past the retry bound.
pub async fn recount(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<Option<MilestoneMeta>> {
    for attempt in 1..=COUNTS_MAX_RETRIES {
        let Some(derived) = derive(state, target, &[number]).await?.pop() else {
            return Ok(None);
        };
        if derived.store(state, target).await? == Cas::Ok {
            return Ok(Some(derived.milestone));
        }
        if attempt < COUNTS_MAX_RETRIES {
            crate::storage::cas_retry_backoff(attempt).await;
        }
    }
    anyhow::bail!("too many CAS conflicts storing a milestone's counts (giving up after {COUNTS_MAX_RETRIES} attempts)")
}

/// Stores the counters of those of `numbers` whose stored ones are wrong. One
/// that changes meanwhile is left to a later call.
async fn heal(state: &TrackerState, target: &TrackerTarget, numbers: &[u64]) -> Result<()> {
    for derived in derive(state, target, numbers).await? {
        if derived.drifted && derived.store(state, target).await? == Cas::Conflict {
            tracing::debug!(target: "gitquarry_tracker::milestone", number = derived.milestone.number, "a milestone changed while its issues were counted");
        }
    }
    Ok(())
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
/// public counts that disagreed corrected in the bucket, which takes another scan:
/// `milestones` don't say which version of each was read before `issues`, and over
/// a later one the count of an issue made confidential since could be stored. That
/// is best-effort, and the view never fails over it or over the repo's workflow
/// being unreadable, which leaves the counters as they are. An issue moving
/// meanwhile can leave the stored value one off until a later call that writes.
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
    let mut drifted = Vec::new();
    for milestone in milestones {
        let (open, closed) = public.get(&milestone.number).copied().unwrap_or_default();
        if read != IssuesRead::Partial && (milestone.open_issues, milestone.closed_issues) != (open, closed) {
            milestone.open_issues = open;
            milestone.closed_issues = closed;
            drifted.push(milestone.number);
        }
        let (open, closed) = confidential.get(&milestone.number).copied().unwrap_or_default();
        milestone.open_issues = milestone.open_issues.saturating_add(open);
        milestone.closed_issues = milestone.closed_issues.saturating_add(closed);
    }
    if read == IssuesRead::Fresh
        && let Err(e) = heal(state, target, &drifted).await
    {
        tracing::warn!(target: "gitquarry_tracker::milestone", repo = %target.uid, error = %without_contents(&e), "couldn't store the recomputed milestone counts");
    }
}
