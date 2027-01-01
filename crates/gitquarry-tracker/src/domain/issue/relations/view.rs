//! What an issue page shows about the issues around one issue: answered
//! from the issue index (`super::super::index`) when it can, by reading
//! every issue of the repo when it can't.

use super::Mirror;
use super::related::related_numbers;
use crate::domain::issue::index;
use crate::domain::issue::mentions::{self, MAX_MENTIONS_SHOWN};
use crate::domain::issue::seen::Seen;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_index::IssueLinks;
use crate::storage::issues::{self, IssueMeta, IssueStatus};
use anyhow::Result;
use gitquarry_wire::mentions::{MentionKind, mentioned_numbers};
use gitquarry_wire::tracker::{MAX_ISSUE_PARENT_DEPTH, Viewer, WorkflowState};
use std::collections::{BTreeSet, HashMap};

/// Children shown on an issue page; past this the list says it is partial.
const MAX_CHILDREN: usize = 100;

/// Issues around the children (their own children and blockers) read for one
/// issue page. The children past it are shown without a [`ChildAround`].
const MAX_AROUND_CHILDREN: usize = 200;

/// Another issue as an issue page lists it, with its status derived from
/// its current workflow state.
#[derive(Debug)]
pub struct IssueRef {
    pub number: u64,
    pub title: String,
    pub status: IssueStatus,
    pub kind: Option<String>,
    pub confidential: bool,
    /// Only in [`IssueRelations::children`] and on the issues of a merge
    /// request.
    pub child: Option<ChildDetail>,
}

/// What the subtask list of an issue page shows of a child besides its link.
#[derive(Debug)]
pub struct ChildDetail {
    pub assignees: Vec<String>,
    pub estimate: Option<u32>,
    /// `None` for a child past [`MAX_AROUND_CHILDREN`], about which nothing is
    /// known rather than that nothing is there.
    pub around: Option<ChildAround>,
}

#[derive(Debug)]
pub struct ChildAround {
    /// An issue still open blocks it.
    pub blocked: bool,
    /// Its own direct children that are closed, out of `total`.
    pub closed: usize,
    pub total: usize,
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
    /// longer reads or that the viewer may not see, at a loop, or after
    /// `MAX_ISSUE_PARENT_DEPTH` levels.
    pub ancestors: Vec<IssueRef>,
    /// Lowest number first.
    pub children: IssueRefs,
    /// The union of both sides of each pair (see [`super::edit_relations`]),
    /// lowest number first.
    pub blocked_by: Vec<IssueRef>,
    pub blocks: Vec<IssueRef>,
    /// Lowest number first.
    pub related: Vec<IssueRef>,
    /// Related issues that can't be parsed, lowest number first: named so the
    /// link, which is stored apart from both, can still be removed.
    pub related_unreadable: Vec<u64>,
    /// Issues whose body mentions `#N` for this issue, newest first (see
    /// `mentions` for what is and isn't read).
    pub mentioned_in: IssueRefs,
    /// Issues that can't be parsed and may belong in any of these lists. The
    /// scan counts every one of the repo, the index only those it can't rule
    /// out. Zero for whoever doesn't see every issue: any may be confidential.
    pub unreadable: usize,
}

/// `issue` as an answer to `viewer` names it, `None` if they may not see it:
/// every issue that another one's answer shows goes through here.
pub(in crate::domain::issue) fn issue_ref(
    viewer: &Viewer,
    issue: &IssueMeta,
    states: &[WorkflowState],
) -> Option<IssueRef> {
    issue.visible_to(viewer).then(|| IssueRef {
        number: issue.number,
        title: issue.title.clone(),
        status: issue.status(states),
        kind: issue.kind.clone(),
        confidential: issue.confidential,
        child: None,
    })
}

/// The issues that the row of one child counts.
#[derive(Default)]
struct Nested {
    children: BTreeSet<u64>,
    blockers: BTreeSet<u64>,
}

impl Nested {
    fn around(&self, status: impl Fn(u64) -> Option<IssueStatus>) -> ChildAround {
        let of = |number: &u64| status(*number);
        let children: Vec<IssueStatus> = self.children.iter().filter_map(of).collect();
        ChildAround {
            blocked: self.blockers.iter().filter_map(of).any(|s| s == IssueStatus::Open),
            closed: children.iter().filter(|s| **s == IssueStatus::Closed).count(),
            total: children.len(),
        }
    }
}

/// [`within_limit`] once what `seen` leaves out is out of `nested`, with all the
/// issues it counts read.
async fn read_nested(seen: &mut Seen<'_>, nested: &mut [Nested]) -> Result<usize> {
    loop {
        for child in nested.iter_mut() {
            child.children.retain(|number| !seen.leaves_out(*number));
            child.blockers.retain(|number| !seen.leaves_out(*number));
        }
        let (fit, named) = within_limit(nested);
        // One of the new ones may be left out and make room for another.
        if !seen.read(named).await? {
            return Ok(fit);
        }
    }
}

/// How many of `nested`, from the first, stay within [`MAX_AROUND_CHILDREN`]
/// issues between them, and those issues.
fn within_limit(nested: &[Nested]) -> (usize, BTreeSet<u64>) {
    let mut named = BTreeSet::new();
    for (fit, child) in nested.iter().enumerate() {
        let mut more = named.clone();
        more.extend(child.children.iter().chain(&child.blockers));
        if more.len() > MAX_AROUND_CHILDREN {
            return (fit, named);
        }
        named = more;
    }
    (nested.len(), named)
}

/// `children` with their details, `nested` holding one entry for each in the
/// same order, of which the first `fit` are known. `status` gives none for an
/// issue `viewer` may not see, which leaves it out of what each child counts.
fn child_refs(
    viewer: &Viewer,
    children: &[&IssueMeta],
    nested: &[Nested],
    fit: usize,
    states: &[WorkflowState],
    status: impl Fn(u64) -> Option<IssueStatus>,
) -> Vec<IssueRef> {
    children
        .iter()
        .zip(nested)
        .enumerate()
        .filter_map(|(i, (child, nested))| {
            Some(IssueRef {
                child: Some(ChildDetail {
                    assignees: child.assignees.clone(),
                    estimate: child.estimate,
                    around: (i < fit).then(|| nested.around(&status)),
                }),
                ..issue_ref(viewer, child, states)?
            })
        })
        .collect()
}

/// Those of `shown` that `viewer` may see, in its order, each with what is
/// around it: from the index when it can answer for them, else from a scan of
/// every issue of the repo. An issue that an entry behind the index names
/// wrongly is not counted.
pub(in crate::domain::issue) async fn with_around(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    shown: &[IssueMeta],
    states: &[WorkflowState],
) -> Result<Vec<IssueRef>> {
    if shown.is_empty() {
        return Ok(Vec::new());
    }
    let shown: Vec<&IssueMeta> = shown.iter().filter(|issue| issue.visible_to(viewer)).collect();
    let entries = match index::trusted(state, target).await {
        Some(_unread) => index::entries(state, target, &shown).await,
        None => None,
    };
    let Some(entries) = entries else {
        let mut found = issues::scan_readable_issues_unfiltered(&state.backend, &state.cipher, &target.uid).await?;
        found.keep_visible_to(viewer);
        let nested = nested_by_scan(&shown, &found.issues);
        let (fit, _named) = within_limit(&nested);
        let status: HashMap<u64, IssueStatus> = found
            .issues
            .iter()
            .map(|issue| (issue.number, issue.status(states)))
            .collect();
        return Ok(child_refs(viewer, &shown, &nested, fit, states, |other| {
            status.get(&other).copied()
        }));
    };
    let mut nested: Vec<Nested> = shown
        .iter()
        .zip(entries)
        .map(|(issue, links)| Nested {
            blockers: links
                .listed_in_blocks
                .iter()
                .chain(&issue.blocked_by)
                .copied()
                .collect(),
            children: links.children,
        })
        .collect();
    let mut seen = Seen::new(state, target, viewer);
    let fit = read_nested(&mut seen, &mut nested).await?;
    for (issue, nested) in shown.iter().zip(&mut nested) {
        let says = |other: &u64, claim: &dyn Fn(&IssueMeta) -> bool| seen.get(*other).is_some_and(claim);
        nested
            .children
            .retain(|child| says(child, &|child| child.parent == Some(issue.number)));
        nested.blockers.retain(|blocker| {
            issue.blocked_by.contains(blocker) || says(blocker, &|blocker| blocker.blocks.contains(&issue.number))
        });
    }
    Ok(child_refs(viewer, &shown, &nested, fit, states, |other| {
        seen.get(other).map(|other| other.status(states))
    }))
}

/// `None` if `number` doesn't exist or `viewer` may not see it. What they may
/// not see is left out before any list is cut or counted.
///
/// With the index trusted this reads the
/// issue, its entry, the issues the entry names (bounded by the caps above
/// and by `MAX_DEPENDENCIES` per list, plus those left out), the entries of its
/// children with the issues those name and the parent chain, whatever the size of
/// the repo; the related ones cost a listing of the repo's links besides.
/// Otherwise, or when an issue the entry names no longer says what the entry claims, it reads every issue of the repo once, as
/// the issue list does; a number that no longer reads is left out either
/// way, and one that can't be parsed is counted.
pub async fn relations(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
) -> Result<Option<IssueRelations>> {
    let (issue, _etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, viewer, number).await?;
    let Some(issue) = issue else {
        return Ok(None);
    };
    let related = related_numbers(state, target, number).await?;
    if let Some((links, unread)) = index::issue_links(state, target, &issue).await
        && let Some(relations) = by_index(state, target, viewer, &issue, &links, &related, unread).await?
    {
        return Ok(Some(relations));
    }
    by_scan(state, target, viewer, number, &related).await
}

/// `None` when an issue the entry names doesn't say what the entry claims:
/// the index is behind, so the caller scans instead and a rebuild starts. One
/// that can't be parsed says nothing either way, and joins `unreadable`.
async fn by_index(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    issue: &IssueMeta,
    links: &IssueLinks,
    related: &BTreeSet<u64>,
    unread: BTreeSet<u64>,
) -> Result<Option<IssueRelations>> {
    let number = issue.number;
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
    let mentioned_by = links.mentioned_by.iter().rev().copied();
    let mut seen = Seen::new(state, target, viewer).with([issue.clone()]);
    // All at once: what is left to read after this makes up for what is left out.
    let batch: BTreeSet<u64> = links
        .children
        .iter()
        .take(MAX_CHILDREN)
        .chain(&blocked_by)
        .chain(&blocks)
        .chain(related)
        .copied()
        .chain(mentioned_by.clone().take(MAX_MENTIONS_SHOWN))
        .collect();
    seen.read(batch).await?;
    let (children, more_children) = seen.first(links.children.iter().copied(), MAX_CHILDREN).await?;
    let (mentioned, more_mentions) = seen.first(mentioned_by, MAX_MENTIONS_SHOWN).await?;

    // Issues are never deleted, so a named number that doesn't read is as
    // much a sign of a stale entry as one that no longer points back.
    let says = |other: &u64, claim: &dyn Fn(&IssueMeta) -> bool| {
        seen.damaged().contains(other) || unread.contains(other) || seen.unfiltered(*other).is_some_and(claim)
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

    let shown: Vec<IssueMeta> = children.iter().filter_map(|child| seen.get(*child).cloned()).collect();
    let shown: Vec<&IssueMeta> = shown.iter().collect();
    let Some(child_links) = index::entries(state, target, &shown).await else {
        return Ok(None);
    };
    let mut nested: Vec<Nested> = shown
        .iter()
        .zip(&child_links)
        .map(|(child, links)| Nested {
            children: links.children.clone(),
            blockers: links
                .listed_in_blocks
                .iter()
                .chain(&child.blocked_by)
                .copied()
                .collect(),
        })
        .collect();
    let fit = read_nested(&mut seen, &mut nested).await?;
    let says = |other: &u64, claim: &dyn Fn(&IssueMeta) -> bool| {
        seen.damaged().contains(other) || unread.contains(other) || seen.unfiltered(*other).is_some_and(claim)
    };
    let agrees = shown.iter().zip(&child_links).take(fit).all(|(child, links)| {
        links
            .children
            .iter()
            .all(|c| says(c, &|i| i.parent == Some(child.number)))
            && links
                .listed_in_blocks
                .iter()
                .all(|b| says(b, &|i| i.blocks.contains(&child.number)))
    });
    if !agrees {
        index::stale(state, target);
        return Ok(None);
    }

    let states = crate::domain::issue::workflow_states(state, target).await?;
    let children = child_refs(viewer, &shown, &nested, fit, &states, |other| {
        seen.get(other).map(|other| other.status(&states))
    });
    let to_ref = |other: &IssueMeta| issue_ref(viewer, other, &states);
    let refs = |seen: &Seen<'_>, numbers: &mut dyn Iterator<Item = &u64>| -> Vec<IssueRef> {
        numbers
            .filter_map(|other| seen.get(*other))
            .filter_map(to_ref)
            .collect()
    };

    let mut ancestors = Vec::new();
    let mut visited = BTreeSet::from([number]);
    let mut next = issue.parent;
    while let Some(parent) = next
        && ancestors.len() < MAX_ISSUE_PARENT_DEPTH
        && visited.insert(parent)
    {
        seen.read([parent]).await?;
        let Some(found) = seen.get(parent) else {
            break;
        };
        ancestors.extend(to_ref(found));
        next = found.parent;
    }
    ancestors.reverse();

    let unreadable: BTreeSet<u64> = if viewer.sees_confidential() {
        unread.union(seen.damaged()).copied().collect()
    } else {
        BTreeSet::new()
    };
    Ok(Some(IssueRelations {
        ancestors,
        children: IssueRefs {
            issues: children,
            partial: more_children,
        },
        blocked_by: refs(&seen, &mut blocked_by.iter().filter(|other| **other != number)),
        blocks: refs(&seen, &mut blocks.iter().filter(|other| **other != number)),
        related: refs(&seen, &mut related.iter()),
        related_unreadable: related.intersection(&unreadable).copied().collect(),
        mentioned_in: IssueRefs {
            issues: refs(&seen, &mut mentioned.iter()),
            partial: more_mentions,
        },
        unreadable: unreadable.len(),
    }))
}

/// One [`Nested`] for each of `children`, in their order.
fn nested_by_scan(children: &[&IssueMeta], all: &[IssueMeta]) -> Vec<Nested> {
    let position: HashMap<u64, usize> = children
        .iter()
        .enumerate()
        .map(|(i, child)| (child.number, i))
        .collect();
    let mut nested: Vec<Nested> = children
        .iter()
        .map(|child| Nested {
            children: BTreeSet::new(),
            blockers: child.blocked_by.iter().copied().collect(),
        })
        .collect();
    for issue in all {
        if let Some(&at) = issue.parent.and_then(|parent| position.get(&parent)) {
            nested[at].children.insert(issue.number);
        }
        for &at in issue.blocks.iter().filter_map(|blocked| position.get(blocked)) {
            nested[at].blockers.insert(issue.number);
        }
    }
    nested
}

async fn by_scan(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    related: &BTreeSet<u64>,
) -> Result<Option<IssueRelations>> {
    let mut listed = issues::scan_readable_issues_unfiltered(&state.backend, &state.cipher, &target.uid).await?;
    listed.keep_visible_to(viewer);
    let all = listed.issues;
    let states = crate::domain::issue::workflow_states(state, target).await?;
    let by_number: HashMap<u64, &IssueMeta> = all.iter().map(|issue| (issue.number, issue)).collect();
    let Some(issue) = by_number.get(&number) else {
        return Ok(None);
    };
    let to_ref = |issue: &IssueMeta| issue_ref(viewer, issue, &states);

    let mut ancestors = Vec::new();
    let mut visited = BTreeSet::from([number]);
    let mut next = issue.parent;
    while let Some(parent) = next
        && ancestors.len() < MAX_ISSUE_PARENT_DEPTH
        && visited.insert(parent)
        && let Some(parent) = by_number.get(&parent)
    {
        ancestors.extend(to_ref(parent));
        next = parent.parent;
    }
    ancestors.reverse();

    let mut children = all.iter().rev().filter(|other| other.parent == Some(number));
    let shown: Vec<&IssueMeta> = children.by_ref().take(MAX_CHILDREN).collect();
    let partial = children.next().is_some();
    let nested = nested_by_scan(&shown, &all);
    let (fit, _named) = within_limit(&nested);
    let children = IssueRefs {
        issues: child_refs(viewer, &shown, &nested, fit, &states, |other| {
            by_number.get(&other).map(|other| other.status(&states))
        }),
        partial,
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
            .filter_map(|other| to_ref(other))
            .collect()
    };
    Ok(Some(IssueRelations {
        ancestors,
        children,
        blocked_by: linked(Mirror::Blocks, &issue.blocked_by),
        blocks: linked(Mirror::BlockedBy, &issue.blocks),
        related: related
            .iter()
            .filter_map(|other| by_number.get(other))
            .filter_map(|other| to_ref(other))
            .collect(),
        related_unreadable: related.intersection(&listed.unreadable).copied().collect(),
        mentioned_in: mentions::mentioned_in(viewer, &all, number, &states),
        unreadable: listed.unreadable.len(),
    }))
}
