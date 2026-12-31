//! The per-milestone issue counters: incremental maintenance on every issue
//! move, and recomputation from the issues themselves to heal drift.
//!
//! Only issues can be assigned to a milestone (`IssueMeta::milestone`); a
//! merge request has no such field, so it never enters a count.

use crate::domain::issue;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueMeta};
use crate::storage::milestones::{self, MilestoneMeta};
use anyhow::Result;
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

/// `(open, closed)` per milestone number, derived from the workflow state of
/// each of `issues`. A milestone none of them points at is absent.
async fn tally(state: &TrackerState, target: &TrackerTarget, issues: &[IssueMeta]) -> Result<HashMap<u64, (u32, u32)>> {
    let states = issue::workflow_states(state, target).await?;
    let mut tally = HashMap::new();
    for issue in issues {
        let Some(number) = issue.milestone else { continue };
        let (open, closed) = tally.entry(number).or_insert((0u32, 0u32));
        if issue.is_open(&states) {
            *open += 1;
        } else {
            *closed += 1;
        }
    }
    Ok(tally)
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

/// Recomputes `number`'s counters from the issues that point at it and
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
    let (open, closed) = tally(state, target, &issues)
        .await?
        .get(&number)
        .copied()
        .unwrap_or_default();
    store_counts(state, target, number, open, closed).await?;
    milestone.open_issues = open;
    milestone.closed_issues = closed;
    Ok(Some(milestone))
}

/// Replaces the counters of `milestones` with what `issues`, every issue of
/// the repo, say. Read `milestones` before `issues`: the other way round an
/// issue moving in between is already in the stored counter and gets
/// overwritten with the older count.
///
/// `store` also writes back the counters that disagreed. Pass it only when
/// `issues` was read for this call: an older listing would undo the update of
/// an issue that moved since. The write is best-effort, and the view never
/// fails over it or over the repo's workflow being unreadable, which leaves
/// the counters as they are. An issue moving between the read and the write
/// can leave the stored value one off until a later call with `store`.
pub async fn reconcile(
    state: &TrackerState,
    target: &TrackerTarget,
    milestones: &mut [MilestoneMeta],
    issues: &[IssueMeta],
    store: bool,
) {
    let counts = match tally(state, target, issues).await {
        Ok(counts) => counts,
        Err(e) => {
            tracing::warn!(target: "gitquarry_tracker::milestone", error = %without_contents(&e), "couldn't derive milestone counts, showing the stored ones");
            return;
        }
    };
    for milestone in milestones {
        let (open, closed) = counts.get(&milestone.number).copied().unwrap_or_default();
        if (milestone.open_issues, milestone.closed_issues) == (open, closed) {
            continue;
        }
        milestone.open_issues = open;
        milestone.closed_issues = closed;
        if store && let Err(e) = store_counts(state, target, milestone.number, open, closed).await {
            tracing::warn!(target: "gitquarry_tracker::milestone", number = milestone.number, error = %without_contents(&e), "couldn't store the recomputed milestone counts");
        }
    }
}
