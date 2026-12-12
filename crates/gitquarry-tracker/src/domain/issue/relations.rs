//! An issue's parent, dependencies and estimate.

use crate::domain::DomainError;
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueMeta, IssueStatus};
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::WorkflowState;
use s3db::Cas;
use std::collections::{BTreeSet, HashMap};

/// Per list. Every entry is a link on two issue pages and a mirror write
/// when saved, so the cap bounds both.
const MAX_DEPENDENCIES: usize = 50;

/// How far any walk up a parent chain goes, when validating a new parent and
/// when building a breadcrumb.
const MAX_PARENT_DEPTH: usize = 32;

const MAX_ESTIMATE: u32 = 1000;

/// Children shown on an issue page; past this the list says it is partial.
const MAX_CHILDREN: usize = 100;

/// Same bound as the issue counter's (`storage::issues`).
const MIRROR_MAX_RETRIES: u32 = 8;

/// Replaces all four fields at once; an empty list or `None` clears one.
pub struct RelationsEdit<'a> {
    pub parent: Option<u64>,
    pub blocks: &'a [u64],
    pub blocked_by: &'a [u64],
    pub estimate: Option<u32>,
}

/// `seen` is shared across both lists, so a number in `blocks` and
/// `blocked_by` at once is refused like any other duplicate: an issue can't
/// both block and wait on the same one.
fn check_list(number: u64, list: &[u64], seen: &mut BTreeSet<u64>, locale: Locale) -> Result<()> {
    if list.len() > MAX_DEPENDENCIES {
        bail!(DomainError::Invalid(i18n::relation_too_many(locale, MAX_DEPENDENCIES)));
    }
    for &other in list {
        if other == number {
            bail!(DomainError::Invalid(i18n::relation_to_itself(locale)));
        }
        if !seen.insert(other) {
            bail!(DomainError::Invalid(i18n::relation_listed_twice(locale, other)));
        }
    }
    Ok(())
}

/// Refuses `parent` for `number` if `number` is already somewhere above it.
/// Walks the snapshot `by_number`, so two concurrent edits can each pass and
/// close a loop together; every reader bounds its walk for that reason.
fn check_parent(number: u64, parent: u64, by_number: &HashMap<u64, &IssueMeta>, locale: Locale) -> Result<()> {
    let mut current = parent;
    for _ in 0..MAX_PARENT_DEPTH {
        if current == number {
            bail!(DomainError::Invalid(i18n::parent_cycle(locale, parent)));
        }
        match by_number.get(&current).and_then(|issue| issue.parent) {
            Some(next) => current = next,
            None => return Ok(()),
        }
    }
    bail!(DomainError::Invalid(i18n::parent_chain_too_deep(
        locale,
        MAX_PARENT_DEPTH
    )))
}

/// Which list of the *other* issue mirrors a list of the edited one.
#[derive(Clone, Copy)]
enum Mirror {
    /// The edited issue's `blocks` lists it, so it lists the edited issue
    /// in its `blocked_by`.
    BlockedBy,
    Blocks,
}

impl Mirror {
    fn list(self, issue: &IssueMeta) -> &Vec<u64> {
        match self {
            Mirror::BlockedBy => &issue.blocked_by,
            Mirror::Blocks => &issue.blocks,
        }
    }

    fn list_mut(self, issue: &mut IssueMeta) -> &mut Vec<u64> {
        match self {
            Mirror::BlockedBy => &mut issue.blocked_by,
            Mirror::Blocks => &mut issue.blocks,
        }
    }
}

/// Refuses linking an issue whose own mirror list is already full: the
/// mirror write would otherwise push it past the cap its own edit form
/// enforces, and that form could then never be saved unchanged.
fn check_room(
    number: u64,
    list: &[u64],
    mirror: Mirror,
    by_number: &HashMap<u64, &IssueMeta>,
    locale: Locale,
) -> Result<()> {
    for other in list {
        let Some(theirs) = by_number.get(other).map(|issue| mirror.list(issue)) else {
            continue;
        };
        if !theirs.contains(&number) && theirs.len() >= MAX_DEPENDENCIES {
            bail!(DomainError::Invalid(i18n::relation_target_full(
                locale,
                *other,
                MAX_DEPENDENCIES
            )));
        }
    }
    Ok(())
}

/// Makes `other`'s `mirror` list hold `number` exactly when `linked`, with
/// its own get/CAS-put retry loop. Writes nothing when it already agrees, so
/// re-saving an unchanged edit costs reads only. Never fails the edit that
/// called it, whose own write has landed by then: a give-up is logged and
/// the pair left one-sided, which readers already tolerate.
async fn sync_mirror(
    state: &TrackerState,
    target: &TrackerTarget,
    other: u64,
    mirror: Mirror,
    number: u64,
    linked: bool,
) {
    for attempt in 1..=MIRROR_MAX_RETRIES {
        let (issue, etag) = match issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, other).await {
            Ok(found) => found,
            Err(e) => {
                tracing::warn!(target: "gitquarry_tracker::domain::issue", repo = %target.uid, issue = number, other, error = %format!("{e:#}"), "reading the other side of a dependency failed; the pair stays one-sided");
                return;
            }
        };
        let Some(mut issue) = issue else {
            return;
        };
        let list = mirror.list_mut(&mut issue);
        if list.contains(&number) == linked {
            return;
        }
        if linked {
            list.push(number);
        } else {
            list.retain(|n| *n != number);
        }
        issue.updated_at = now_stamp();
        match issues::put_issue(
            state.backend.as_ref(),
            &state.cipher,
            &target.uid,
            &issue,
            etag.as_deref(),
        )
        .await
        {
            Ok(Cas::Ok) => return,
            Ok(Cas::Conflict) if attempt < MIRROR_MAX_RETRIES => crate::storage::cas_retry_backoff(attempt).await,
            Ok(Cas::Conflict) => break,
            Err(e) => {
                tracing::warn!(target: "gitquarry_tracker::domain::issue", repo = %target.uid, issue = number, other, error = %format!("{e:#}"), "writing the other side of a dependency failed; the pair stays one-sided");
                return;
            }
        }
    }
    tracing::warn!(target: "gitquarry_tracker::domain::issue", repo = %target.uid, issue = number, other, "too many CAS conflicts on the other side of a dependency; the pair stays one-sided");
}

/// Sets `number`'s parent, dependencies and estimate. Every number named
/// must be an issue of `target` (the only collection consulted, so another
/// repo's issue can't be named), other than `number` itself, at most once
/// across both dependency lists, and a parent must not close a loop.
///
/// `blocks`/`blocked_by` are kept symmetric: once this issue's own CAS write
/// lands, each issue on the other side of a pair that changed gets its
/// mirror list rewritten under its own CAS retry loop. There is no
/// transaction across two objects, so a crash, a storage error or a CAS
/// give-up between the two writes leaves a pair one-sided. Readers take the
/// union of both sides (`relations`), so a half-done link shows as linked
/// and a half-done unlink still shows as linked; saving either issue again
/// finishes it, since the pairs rewritten here are every pair either side
/// mentions, not only those this edit changed. `Cas::Conflict` means this
/// issue changed under the edit and nothing at all was written.
///
/// Reads every issue of the repo once to validate against and to find those
/// half-done pairs, so it costs what the issue list does.
pub async fn edit_relations(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    edit: RelationsEdit<'_>,
    locale: Locale,
) -> Result<Cas> {
    if edit.estimate.is_some_and(|points| points > MAX_ESTIMATE) {
        bail!(DomainError::Invalid(i18n::estimate_out_of_range(locale, MAX_ESTIMATE)));
    }
    if edit.parent == Some(number) {
        bail!(DomainError::Invalid(i18n::relation_to_itself(locale)));
    }
    let mut named = BTreeSet::new();
    check_list(number, edit.blocks, &mut named, locale)?;
    check_list(number, edit.blocked_by, &mut named, locale)?;

    let all = issues::list_issues(&state.backend, &state.cipher, &target.uid).await?;
    let by_number: HashMap<u64, &IssueMeta> = all.iter().map(|issue| (issue.number, issue)).collect();
    if !by_number.contains_key(&number) {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    }
    if let Some(missing) = edit.parent.iter().chain(&named).find(|n| !by_number.contains_key(n)) {
        bail!(DomainError::Invalid(i18n::relation_unknown_issue(locale, *missing)));
    }
    if let Some(parent) = edit.parent {
        check_parent(number, parent, &by_number, locale)?;
    }
    check_room(number, edit.blocks, Mirror::BlockedBy, &by_number, locale)?;
    check_room(number, edit.blocked_by, Mirror::Blocks, &by_number, locale)?;

    let (issue, etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
    let Some(mut issue) = issue else {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    };
    let pairs = |mirror: Mirror, ours: &[u64], new: &[u64]| -> BTreeSet<u64> {
        all.iter()
            .filter(|other| mirror.list(other).contains(&number))
            .map(|other| other.number)
            .chain(ours.iter().chain(new).copied())
            .filter(|other| *other != number)
            .collect()
    };
    let blocks_pairs = pairs(Mirror::BlockedBy, &issue.blocks, edit.blocks);
    let blocked_by_pairs = pairs(Mirror::Blocks, &issue.blocked_by, edit.blocked_by);

    issue.parent = edit.parent;
    issue.blocks = edit.blocks.to_vec();
    issue.blocked_by = edit.blocked_by.to_vec();
    issue.estimate = edit.estimate;
    issue.updated_at = now_stamp();
    let cas = issues::put_issue(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &issue,
        etag.as_deref(),
    )
    .await?;
    if cas != Cas::Ok {
        return Ok(cas);
    }
    for other in blocks_pairs {
        sync_mirror(
            state,
            target,
            other,
            Mirror::BlockedBy,
            number,
            edit.blocks.contains(&other),
        )
        .await;
    }
    for other in blocked_by_pairs {
        sync_mirror(
            state,
            target,
            other,
            Mirror::Blocks,
            number,
            edit.blocked_by.contains(&other),
        )
        .await;
    }
    Ok(cas)
}

/// Another issue as an issue page lists it, with its status derived from
/// its current workflow state.
#[derive(Debug)]
pub struct IssueRef {
    pub number: u64,
    pub title: String,
    pub status: IssueStatus,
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
    /// longer reads, at a loop, or after `MAX_PARENT_DEPTH` levels.
    pub ancestors: Vec<IssueRef>,
    /// Lowest number first.
    pub children: IssueRefs,
    /// The union of both sides of each pair (see [`edit_relations`]), lowest
    /// number first.
    pub blocked_by: Vec<IssueRef>,
    pub blocks: Vec<IssueRef>,
    /// Issues whose body mentions `#N` for this issue (see
    /// `mentions::mentioned_in` for what is and isn't scanned).
    pub mentioned_in: IssueRefs,
}

pub(super) fn issue_ref(issue: &IssueMeta, states: &[WorkflowState]) -> IssueRef {
    IssueRef {
        number: issue.number,
        title: issue.title.clone(),
        status: issue.status(states),
    }
}

/// `None` if `number` doesn't exist. Reads every issue of the repo once
/// (there is no index of parents or dependencies), the same scan the issue
/// list makes; a number that no longer reads is left out.
pub async fn relations(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<Option<IssueRelations>> {
    let all = issues::list_issues(&state.backend, &state.cipher, &target.uid).await?;
    let states = super::workflow_states(state, target).await?;
    let by_number: HashMap<u64, &IssueMeta> = all.iter().map(|issue| (issue.number, issue)).collect();
    let Some(issue) = by_number.get(&number) else {
        return Ok(None);
    };
    let to_ref = |issue: &IssueMeta| issue_ref(issue, &states);

    let mut ancestors = Vec::new();
    let mut visited = BTreeSet::from([number]);
    let mut next = issue.parent;
    while let Some(parent) = next
        && ancestors.len() < MAX_PARENT_DEPTH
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
        mentioned_in: super::mentions::mentioned_in(&all, number, &states),
    }))
}
