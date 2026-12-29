//! What an issue page shows about the issues around one issue: answered
//! from the issue index (`super::super::index`) when it can, by reading
//! every issue of the repo when it can't.

use super::Mirror;
use crate::domain::issue::index;
use crate::domain::issue::mentions::{self, MAX_MENTIONS_SHOWN};
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_index::IssueLinks;
use crate::storage::issues::{self, IssueMeta, IssueStatus};
use anyhow::Result;
use gitquarry_wire::mentions::{MentionKind, mentioned_numbers};
use gitquarry_wire::tracker::MAX_ISSUE_PARENT_DEPTH;
use gitquarry_wire::tracker::WorkflowState;
use std::collections::{BTreeSet, HashMap};

/// Children shown on an issue page; past this the list says it is partial.
const MAX_CHILDREN: usize = 100;

/// Another issue as an issue page lists it, with its status derived from
/// its current workflow state.
#[derive(Debug)]
pub struct IssueRef {
    pub number: u64,
    pub title: String,
    pub status: IssueStatus,
    pub kind: Option<String>,
}

/// A list cut at a fixed size; `partial` says the cut happened.
#[derive(Debug, Default)]
pub struct IssueRefs {
    pub issues: Vec<IssueRef>,
    pub partial: bool,
}

/// What an issue page shows about the issues around one issue.
#[derive(Debug)]
pub struct IssueRelations {
    /// Root first, ending with the direct parent. Stops at a parent that no
    /// longer reads, at a loop, or after `MAX_ISSUE_PARENT_DEPTH` levels.
    pub ancestors: Vec<IssueRef>,
    /// Lowest number first.
    pub children: IssueRefs,
    /// The union of both sides of each pair (see [`super::edit_relations`]),
    /// lowest number first.
    pub blocked_by: Vec<IssueRef>,
    pub blocks: Vec<IssueRef>,
    /// Issues whose body mentions `#N` for this issue, newest first (see
    /// `mentions` for what is and isn't read).
    pub mentioned_in: IssueRefs,
    /// Issues that can't be parsed and may belong in any of these lists. The
    /// scan counts every one of the repo, the index only those it can't rule
    /// out.
    pub unreadable: usize,
}

pub(in crate::domain::issue) fn issue_ref(issue: &IssueMeta, states: &[WorkflowState]) -> IssueRef {
    IssueRef {
        number: issue.number,
        title: issue.title.clone(),
        status: issue.status(states),
        kind: issue.kind.clone(),
    }
}

/// `None` if `number` doesn't exist. With the index trusted this reads the
/// issue, its entry, the issues the entry names (bounded by the caps above
/// and by `MAX_DEPENDENCIES` per list) and the parent chain, whatever the
/// size of the repo. Otherwise, or when an issue the entry names no longer
/// says what the entry claims, it reads every issue of the repo once, as
/// the issue list does; a number that no longer reads is left out either
/// way, and one that can't be parsed is counted.
pub async fn relations(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<Option<IssueRelations>> {
    let (issue, _etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
    let Some(issue) = issue else {
        return Ok(None);
    };
    if let Some((links, unread)) = index::issue_links(state, target, &issue).await
        && let Some(relations) = by_index(state, target, &issue, &links, unread).await?
    {
        return Ok(Some(relations));
    }
    by_scan(state, target, number).await
}

/// `None` when an issue the entry names doesn't say what the entry claims:
/// the index is behind, so the caller scans instead and a rebuild starts. One
/// that can't be parsed says nothing either way, and joins `unreadable`.
async fn by_index(
    state: &TrackerState,
    target: &TrackerTarget,
    issue: &IssueMeta,
    links: &IssueLinks,
    mut unreadable: BTreeSet<u64>,
) -> Result<Option<IssueRelations>> {
    let number = issue.number;
    let children: Vec<u64> = links.children.iter().take(MAX_CHILDREN).copied().collect();
    let blocked_by: BTreeSet<u64> = links
        .listed_in_blocks
        .iter()
        .chain(&issue.blocked_by)
        .copied()
        .collect();
    let blocks: BTreeSet<u64> = links
        .listed_in_blocked_by
        .iter()
        .chain(&issue.blocks)
        .copied()
        .collect();
    let mentioned: Vec<u64> = links
        .mentioned_by
        .iter()
        .rev()
        .take(MAX_MENTIONS_SHOWN)
        .copied()
        .collect();
    let wanted: Vec<u64> = children
        .iter()
        .chain(&blocked_by)
        .chain(&blocks)
        .chain(&mentioned)
        .copied()
        .filter(|other| *other != number)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let found = issues::get_readable_issues(state.backend.as_ref(), &state.cipher, &target.uid, &wanted).await?;
    unreadable.extend(found.unreadable);
    let fetched: HashMap<u64, IssueMeta> = found.issues.into_iter().map(|other| (other.number, other)).collect();

    // Issues are never deleted, so a named number that doesn't read is as
    // much a sign of a stale entry as one that no longer points back.
    let says = |other: &u64, claim: &dyn Fn(&IssueMeta) -> bool| {
        unreadable.contains(other) || fetched.get(other).is_some_and(claim)
    };
    let agrees = children.iter().all(|c| says(c, &|i| i.parent == Some(number)))
        && links
            .listed_in_blocks
            .iter()
            .all(|b| says(b, &|i| i.blocks.contains(&number)))
        && links
            .listed_in_blocked_by
            .iter()
            .all(|b| says(b, &|i| i.blocked_by.contains(&number)))
        && mentioned
            .iter()
            .all(|m| says(m, &|i| mentioned_numbers(&i.body, MentionKind::Issue).contains(&number)));
    if !agrees {
        index::stale(state, target);
        return Ok(None);
    }

    let states = crate::domain::issue::workflow_states(state, target).await?;
    let to_ref = |other: &IssueMeta| issue_ref(other, &states);
    let refs = |numbers: &mut dyn Iterator<Item = &u64>| -> Vec<IssueRef> {
        numbers.filter_map(|other| fetched.get(other)).map(to_ref).collect()
    };

    let mut ancestors = Vec::new();
    let mut visited = BTreeSet::from([number]);
    let mut next = issue.parent;
    while let Some(parent) = next
        && ancestors.len() < MAX_ISSUE_PARENT_DEPTH
        && visited.insert(parent)
    {
        let found = issues::get_readable_issues(state.backend.as_ref(), &state.cipher, &target.uid, &[parent]).await?;
        unreadable.extend(found.unreadable);
        let Some(found) = found.issues.first() else {
            break;
        };
        ancestors.push(to_ref(found));
        next = found.parent;
    }
    ancestors.reverse();

    Ok(Some(IssueRelations {
        ancestors,
        children: IssueRefs {
            issues: refs(&mut children.iter()),
            partial: links.children.len() > MAX_CHILDREN,
        },
        blocked_by: refs(&mut blocked_by.iter().filter(|other| **other != number)),
        blocks: refs(&mut blocks.iter().filter(|other| **other != number)),
        mentioned_in: IssueRefs {
            issues: refs(&mut mentioned.iter()),
            partial: links.mentioned_by.len() > MAX_MENTIONS_SHOWN,
        },
        unreadable: unreadable.len(),
    }))
}

async fn by_scan(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<Option<IssueRelations>> {
    let listed = issues::list_readable_issues(&state.backend, &state.cipher, &target.uid).await?;
    let all = listed.items;
    let states = crate::domain::issue::workflow_states(state, target).await?;
    let by_number: HashMap<u64, &IssueMeta> = all.iter().map(|issue| (issue.number, issue)).collect();
    let Some(issue) = by_number.get(&number) else {
        return Ok(None);
    };
    let to_ref = |issue: &IssueMeta| issue_ref(issue, &states);

    let mut ancestors = Vec::new();
    let mut visited = BTreeSet::from([number]);
    let mut next = issue.parent;
    while let Some(parent) = next
        && ancestors.len() < MAX_ISSUE_PARENT_DEPTH
        && visited.insert(parent)
        && let Some(parent) = by_number.get(&parent)
    {
        ancestors.push(to_ref(parent));
        next = parent.parent;
    }
    ancestors.reverse();

    let mut children = all.iter().rev().filter(|other| other.parent == Some(number));
    let shown = children.by_ref().take(MAX_CHILDREN).map(&to_ref).collect();
    let children = IssueRefs {
        issues: shown,
        partial: children.next().is_some(),
    };

    let linked = |mirror: Mirror, ours: &[u64]| -> Vec<IssueRef> {
        all.iter()
            .filter(|other| mirror.list(other).contains(&number))
            .map(|other| other.number)
            .chain(ours.iter().copied())
            .filter(|other| *other != number)
            .collect::<BTreeSet<u64>>()
            .iter()
            .filter_map(|other| by_number.get(other))
            .map(|other| to_ref(other))
            .collect()
    };
    Ok(Some(IssueRelations {
        ancestors,
        children,
        blocked_by: linked(Mirror::Blocks, &issue.blocked_by),
        blocks: linked(Mirror::BlockedBy, &issue.blocks),
        mentioned_in: mentions::mentioned_in(&all, number, &states),
        unreadable: listed.unreadable,
    }))
}
