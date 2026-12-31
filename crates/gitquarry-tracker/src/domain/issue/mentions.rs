//! Incoming references: which issues of the repo mention an issue (`#N`) or
//! a merge request (`!N`).
//! Answered from the issue index (`super::index`) when it can, otherwise
//! worked out at read time from issue bodies. Comments are never read for
//! mentions, by either path, since each issue's thread is its own listing
//! plus one read per comment.

use super::index;
use super::relations::{IssueRefs, issue_ref};
use super::seen::Seen;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueMeta};
use anyhow::Result;
use gitquarry_wire::mentions::{MentionKind, mentioned_numbers};
use gitquarry_wire::tracker::{Viewer, WorkflowState};

/// Bodies scanned per page view, newest issues first; an older mention past
/// this is missed and the list says it is partial. A body is up to 64 KiB,
/// so this bounds the text one view scans.
const MAX_SCANNED: usize = 500;

/// Mentioning issues listed when the index answers, newest first; past this
/// the list says it is partial. [`MAX_SCANNED`] cuts the issues a scan reads
/// instead, so the two cuts differ, but both only matter past 100 mentions.
pub(super) const MAX_MENTIONS_SHOWN: usize = 100;

fn mentions(text: &str, kind: MentionKind, number: u64) -> bool {
    mentioned_numbers(text, kind).contains(&number)
}

/// `all` newest first, as `list_issues_unfiltered` returns it, and only what `viewer`
/// may see, since it is cut here. `number` itself is
/// skipped: an issue mentioning its own number isn't a reference.
pub(super) fn mentioned_in(viewer: &Viewer, all: &[IssueMeta], number: u64, states: &[WorkflowState]) -> IssueRefs {
    refs_where(viewer, all, states, |issue| {
        issue.number != number && mentions(&issue.body, MentionKind::Issue, number)
    })
}

/// The issues that mention a merge request.
#[derive(Debug)]
pub struct MergeRequestMentions {
    pub mentioned_in: IssueRefs,
    /// As [`super::IssueRelations::unreadable`].
    pub unreadable: usize,
}

/// Issues that `viewer` may see mentioning merge request `number` as `!number`;
/// a `#number` is a mention of the issue with that number, never of the merge
/// request.
pub async fn merge_request_mentions(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
) -> Result<MergeRequestMentions> {
    if let Some((links, mut unreadable)) = index::merge_request_links(state, target, number).await {
        let mut seen = Seen::new(state, target, viewer);
        let mentioned_by = links.mentioned_by.iter().rev().copied();
        let (shown, partial) = seen.first(mentioned_by, MAX_MENTIONS_SHOWN).await?;
        // Issues are never deleted, so one that isn't there, like one that
        // no longer mentions `!number`, means the entry is behind.
        let agrees = shown.iter().all(|other| {
            seen.damaged().contains(other)
                || seen
                    .get(*other)
                    .is_some_and(|issue| mentions(&issue.body, MentionKind::MergeRequest, number))
        });
        if agrees {
            let states = super::workflow_states(state, target).await?;
            unreadable.extend(seen.damaged());
            return Ok(MergeRequestMentions {
                mentioned_in: IssueRefs {
                    issues: shown
                        .iter()
                        .filter_map(|other| issue_ref(viewer, seen.get(*other)?, &states))
                        .collect(),
                    partial,
                },
                unreadable: if viewer.sees_confidential() {
                    unreadable.len()
                } else {
                    0
                },
            });
        }
        index::stale(state, target);
    }
    let mut all = issues::scan_readable_issues_unfiltered(&state.backend, &state.cipher, &target.uid).await?;
    all.keep_visible_to(viewer);
    let states = super::workflow_states(state, target).await?;
    Ok(MergeRequestMentions {
        mentioned_in: refs_where(viewer, &all.issues, &states, |issue| {
            mentions(&issue.body, MentionKind::MergeRequest, number)
        }),
        unreadable: all.unreadable.len(),
    })
}

fn refs_where(
    viewer: &Viewer,
    all: &[IssueMeta],
    states: &[WorkflowState],
    keep: impl Fn(&IssueMeta) -> bool,
) -> IssueRefs {
    IssueRefs {
        issues: all
            .iter()
            .take(MAX_SCANNED)
            .filter(|issue| keep(issue))
            .filter_map(|issue| issue_ref(viewer, issue, states))
            .collect(),
        partial: all.len() > MAX_SCANNED,
    }
}
