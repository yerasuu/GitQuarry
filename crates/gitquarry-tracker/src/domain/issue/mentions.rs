//! Incoming `#N` references: which issues of the repo mention a number.
//! Worked out at read time from issue bodies, with no index; comments are
//! not scanned, since each issue's thread is its own listing plus one read
//! per comment, too much to repeat on every page view.

use super::relations::{IssueRefs, issue_ref};
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueMeta};
use anyhow::Result;
use gitquarry_wire::tracker::WorkflowState;

/// Bodies scanned per page view, newest issues first; an older mention past
/// this is missed and the list says it is partial. A body is up to 64 KiB,
/// so this bounds the text one view scans.
const MAX_SCANNED: usize = 500;

/// Whether `text` holds `#number` as a mention, by the same rule webui links
/// one with (`webui::markdown::scan_number_mentions`): `#` not glued to the
/// end of a word, then digits. Unlike webui it reads raw text, so a `#N`
/// inside a code block counts here though it renders as plain code there.
fn mentions(text: &str, number: u64) -> bool {
    text.match_indices('#').any(|(at, _)| {
        let glued = text[..at]
            .bytes()
            .next_back()
            .is_some_and(|b| b.is_ascii_alphanumeric());
        let rest = &text[at + 1..];
        let digits = &rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())];
        !glued && !digits.is_empty() && digits.parse() == Ok(number)
    })
}

/// `all` newest first, as `list_issues` returns it. `number` itself is
/// skipped: an issue mentioning its own number isn't a reference.
pub(super) fn mentioned_in(all: &[IssueMeta], number: u64, states: &[WorkflowState]) -> IssueRefs {
    IssueRefs {
        issues: all
            .iter()
            .take(MAX_SCANNED)
            .filter(|issue| issue.number != number && mentions(&issue.body, number))
            .map(|issue| issue_ref(issue, states))
            .collect(),
        partial: all.len() > MAX_SCANNED,
    }
}

/// Issues mentioning merge request `number`. Empty when an issue with the
/// same number exists: webui links `#N` to the issue then
/// (`components::resolve_number_mentions`), so those mentions are the
/// issue's, not the merge request's.
pub async fn merge_request_mentions(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<IssueRefs> {
    let all = issues::list_issues(&state.backend, &state.cipher, &target.uid).await?;
    if all.iter().any(|issue| issue.number == number) {
        return Ok(IssueRefs::default());
    }
    let states = super::workflow_states(state, target).await?;
    Ok(mentioned_in(&all, number, &states))
}
