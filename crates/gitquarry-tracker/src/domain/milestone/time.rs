//! What the time of a milestone's issues adds up to.

use crate::storage::issue_time::TimeSpent;
use crate::storage::issues::IssueMeta;
use std::collections::HashMap;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MilestoneTime {
    /// Minutes, as `estimated`.
    pub spent: u64,
    pub estimated: u64,
    /// Issues with no time estimate.
    pub without_estimate: u32,
    /// Some entry that can't be parsed is missing from `spent`.
    pub partial: bool,
}

/// The totals of each milestone that one of `issues` is on, open or closed.
/// `issues` have to be only those that whoever gets the totals may see: a sum over
/// any other tells of it. `spent` holds what is logged on each.
pub fn time_totals<'a>(
    issues: impl Iterator<Item = &'a IssueMeta>,
    spent: &HashMap<u64, TimeSpent>,
) -> HashMap<u64, MilestoneTime> {
    let mut totals: HashMap<u64, MilestoneTime> = HashMap::new();
    for issue in issues {
        let Some(milestone) = issue.milestone else { continue };
        let total = totals.entry(milestone).or_default();
        let logged = spent.get(&issue.number).copied().unwrap_or_default();
        total.spent = total.spent.saturating_add(logged.minutes);
        total.partial |= logged.unreadable > 0;
        match issue.time_estimate {
            Some(minutes) => total.estimated = total.estimated.saturating_add(u64::from(minutes)),
            None => total.without_estimate = total.without_estimate.saturating_add(1),
        }
    }
    totals
}
