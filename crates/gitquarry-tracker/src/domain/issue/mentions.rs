//! Incoming references: which issues of the repo mention an issue (`#N`) or
//! a merge request (`!N`).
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

/// Whether `text` holds `{sigil}number` as a mention, by the same rule webui
/// links one with (`webui::markdown::scan_number_mentions`): the sigil not
/// glued to the end of a word, then digits. Unlike webui it reads raw text,
/// so a mention inside a code block counts here though it renders as plain
/// code there.
fn mentions(text: &str, sigil: char, number: u64) -> bool {
    text.match_indices(sigil).any(|(at, _)| {
        let glued = text[..at]
            .bytes()
            .next_back()
            .is_some_and(|b| b.is_ascii_alphanumeric());
        let rest = &text[at + sigil.len_utf8()..];
        let digits = &rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())];
        !glued && !digits.is_empty() && digits.parse() == Ok(number)
    })
}

/// `all` newest first, as `list_issues` returns it. `number` itself is
/// skipped: an issue mentioning its own number isn't a reference.
pub(super) fn mentioned_in(all: &[IssueMeta], number: u64, states: &[WorkflowState]) -> IssueRefs {
    refs_where(all, states, |issue| {
        issue.number != number && mentions(&issue.body, '#', number)
    })
}

/// Issues mentioning merge request `number` as `!number`; a `#number` is a
/// mention of the issue with that number, never of the merge request.
pub async fn merge_request_mentions(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<IssueRefs> {
    let all = issues::list_issues(&state.backend, &state.cipher, &target.uid).await?;
    let states = super::workflow_states(state, target).await?;
    Ok(refs_where(&all, &states, |issue| mentions(&issue.body, '!', number)))
}

fn refs_where(all: &[IssueMeta], states: &[WorkflowState], keep: impl Fn(&IssueMeta) -> bool) -> IssueRefs {
    IssueRefs {
        issues: all
            .iter()
            .take(MAX_SCANNED)
            .filter(|issue| keep(issue))
            .map(|issue| issue_ref(issue, states))
            .collect(),
        partial: all.len() > MAX_SCANNED,
    }
}
