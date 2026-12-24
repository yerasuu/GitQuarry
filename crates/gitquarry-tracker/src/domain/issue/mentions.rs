//! Incoming references: which issues of the repo mention an issue (`#N`) or
//! a merge request (`!N`).
//! Answered from the issue index (`super::index`) when it can, otherwise
//! worked out at read time from issue bodies. Comments are never read for
//! mentions, by either path, since each issue's thread is its own listing
//! plus one read per comment.

use super::index;
use super::relations::{IssueRefs, issue_ref};
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueMeta};
use anyhow::Result;
use gitquarry_wire::tracker::WorkflowState;
use std::collections::BTreeSet;

/// Bodies scanned per page view, newest issues first; an older mention past
/// this is missed and the list says it is partial. A body is up to 64 KiB,
/// so this bounds the text one view scans.
const MAX_SCANNED: usize = 500;

/// Mentioning issues listed when the index answers, newest first; past this
/// the list says it is partial. [`MAX_SCANNED`] cuts the issues a scan reads
/// instead, so the two cuts differ, but both only matter past 100 mentions.
pub(super) const MAX_MENTIONS_SHOWN: usize = 100;

/// Distinct numbers one body can mention and have them count, in the order
/// they first appear. The index writes one entry per number mentioned, so
/// this bounds the writes one edit causes; the scan applies the same cut so
/// both answer alike.
const MAX_MENTIONS_PER_BODY: usize = 100;

/// The numbers `text` mentions as `{sigil}N`, by the same rule webui links
/// one with (`webui::markdown::scan_number_mentions`): the sigil not glued
/// to the end of a word, then digits. Unlike webui it reads raw text, so a
/// mention inside a code block counts here though it renders as plain code
/// there. Past [`MAX_MENTIONS_PER_BODY`] distinct numbers the rest are
/// ignored.
pub(super) fn mentioned_numbers(text: &str, sigil: char) -> BTreeSet<u64> {
    let mut found = BTreeSet::new();
    for (at, _) in text.match_indices(sigil) {
        if found.len() == MAX_MENTIONS_PER_BODY {
            break;
        }
        let glued = text[..at]
            .bytes()
            .next_back()
            .is_some_and(|b| b.is_ascii_alphanumeric());
        let rest = &text[at + sigil.len_utf8()..];
        let digits = &rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())];
        if !glued && let Ok(number) = digits.parse() {
            found.insert(number);
        }
    }
    found
}

fn mentions(text: &str, sigil: char, number: u64) -> bool {
    mentioned_numbers(text, sigil).contains(&number)
}

/// `all` newest first, as `list_issues` returns it. `number` itself is
/// skipped: an issue mentioning its own number isn't a reference.
pub(super) fn mentioned_in(all: &[IssueMeta], number: u64, states: &[WorkflowState]) -> IssueRefs {
    refs_where(all, states, |issue| {
        issue.number != number && mentions(&issue.body, '#', number)
    })
}

/// The issues that mention a merge request.
#[derive(Debug)]
pub struct MergeRequestMentions {
    pub mentioned_in: IssueRefs,
    /// As [`super::IssueRelations::unreadable`].
    pub unreadable: usize,
}

/// Issues mentioning merge request `number` as `!number`; a `#number` is a
/// mention of the issue with that number, never of the merge request.
pub async fn merge_request_mentions(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
) -> Result<MergeRequestMentions> {
    if let Some((links, mut unreadable)) = index::merge_request_links(state, target, number).await {
        let shown: Vec<u64> = links
            .mentioned_by
            .iter()
            .rev()
            .take(MAX_MENTIONS_SHOWN)
            .copied()
            .collect();
        let found = issues::get_readable_issues(state.backend.as_ref(), &state.cipher, &target.uid, &shown).await?;
        // Issues are never deleted, so one that isn't there, like one that
        // no longer mentions `!number`, means the entry is behind.
        if found.issues.len() + found.unreadable.len() == shown.len()
            && found
                .issues
                .iter()
                .all(|issue| mentioned_numbers(&issue.body, '!').contains(&number))
        {
            let states = super::workflow_states(state, target).await?;
            unreadable.extend(found.unreadable);
            return Ok(MergeRequestMentions {
                mentioned_in: IssueRefs {
                    issues: found.issues.iter().map(|issue| issue_ref(issue, &states)).collect(),
                    partial: links.mentioned_by.len() > MAX_MENTIONS_SHOWN,
                },
                unreadable: unreadable.len(),
            });
        }
        index::stale(state, target);
    }
    let all = issues::list_readable_issues(&state.backend, &state.cipher, &target.uid).await?;
    let states = super::workflow_states(state, target).await?;
    Ok(MergeRequestMentions {
        mentioned_in: refs_where(&all.items, &states, |issue| mentions(&issue.body, '!', number)),
        unreadable: all.unreadable,
    })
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
