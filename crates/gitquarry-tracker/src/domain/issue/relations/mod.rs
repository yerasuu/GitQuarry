//! An issue's parent, dependencies and estimate: editing them here, reading
//! them for an issue page in [`view`].

use crate::domain::DomainError;
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_events::IssueEventKind;
use crate::storage::issues::{self, IssueMeta};
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::{MAX_ISSUE_ESTIMATE, MAX_ISSUE_PARENT_DEPTH, Viewer};
use gitquarry_wire::without_contents;
use s3db::Cas;
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};

mod damaged;
mod related;
mod view;

pub use related::{RelatedEdit, RelatedIssues, edit_related, related};
pub use view::{ChildAround, ChildDetail, IssueRef, IssueRefs, IssueRelations, relations};
pub(super) use view::{issue_ref, with_around};

/// Per list. Every entry is a link on two issue pages and a mirror write
/// when saved, so the cap bounds both.
const MAX_DEPENDENCIES: usize = 50;

/// Same bound as the issue counter's (`storage::issues`).
const MIRROR_MAX_RETRIES: u32 = 8;

/// Replaces all four fields at once; an empty list or `None` clears one.
pub struct RelationsEdit<'a> {
    /// Who makes the edit, recorded on each event it causes, on this issue
    /// and on each one whose mirror list it rewrites.
    pub actor: &'a str,
    /// Whether `actor` is `Developer` or above on the repo. Without it the
    /// edit may only rewrite the mirror list of an unlocked issue `actor`
    /// opened, the same reach `actor` would have editing that issue itself.
    pub is_moderator: bool,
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
fn check_parent(number: u64, parent: u64, by_number: &HashMap<u64, IssueMeta>, locale: Locale) -> Result<()> {
    let mut current = parent;
    for _ in 0..MAX_ISSUE_PARENT_DEPTH {
        if current == number {
            bail!(DomainError::Invalid(i18n::parent_cycle(locale, parent, number)));
        }
        match by_number.get(&current).and_then(|issue| issue.parent) {
            Some(next) => current = next,
            None => return Ok(()),
        }
    }
    bail!(DomainError::Invalid(i18n::parent_chain_too_deep(
        locale,
        MAX_ISSUE_PARENT_DEPTH
    )))
}

/// Adds to `by_number` the issues from `parent` up that it lacks, as far as
/// [`check_parent`] walks them for `number`. Stops at one that can't be parsed
/// and answers its number: a loop through it can't be ruled out.
async fn read_chain(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    parent: Option<u64>,
    by_number: &mut HashMap<u64, IssueMeta>,
) -> Result<Option<u64>> {
    let mut next = parent;
    for _ in 0..MAX_ISSUE_PARENT_DEPTH {
        let Some(current) = next.filter(|n| *n != number) else {
            break;
        };
        next = match by_number.entry(current) {
            Entry::Occupied(known) => known.get().parent,
            Entry::Vacant(slot) => {
                let found = issues::get_readable_issues_unfiltered(
                    state.backend.as_ref(),
                    &state.cipher,
                    &target.uid,
                    &[current],
                )
                .await?;
                if found.unreadable.contains(&current) {
                    return Ok(Some(current));
                }
                let Some(found) = found.issues.into_iter().next() else {
                    break;
                };
                slot.insert(found).parent
            }
        };
    }
    Ok(None)
}

/// Refuses `parent` as the new parent of `number` for what [`edit_relations`]
/// would, the levels of their kinds aside, which the caller checks once it
/// knows the kind `number` ends up with. Answers the parent for that.
pub(super) async fn check_new_parent(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    parent: u64,
    locale: Locale,
) -> Result<IssueMeta> {
    if parent == number {
        bail!(DomainError::Invalid(i18n::relation_to_itself(locale)));
    }
    let mut by_number = HashMap::new();
    if let Some(damaged) = read_chain(state, target, number, Some(parent), &mut by_number).await? {
        bail!(damaged::refusal(&BTreeSet::from([damaged]), locale));
    }
    check_parent(number, parent, &by_number, locale)?;
    match by_number.remove(&parent) {
        Some(parent) => Ok(parent),
        None => bail!(DomainError::Invalid(i18n::relation_unknown_issue(locale, parent))),
    }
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

    /// The event on the other issue's thread once its list gained or lost
    /// `number`.
    fn event(self, number: u64, linked: bool) -> IssueEventKind {
        match (self, linked) {
            (Mirror::BlockedBy, true) => IssueEventKind::BlockedByAdded { issue: number },
            (Mirror::BlockedBy, false) => IssueEventKind::BlockedByRemoved { issue: number },
            (Mirror::Blocks, true) => IssueEventKind::BlocksAdded { issue: number },
            (Mirror::Blocks, false) => IssueEventKind::BlocksRemoved { issue: number },
        }
    }
}

/// Whether a caller below `Developer` may have `other`'s mirror list
/// rewritten by an edit of theirs.
fn may_mirror_onto(other: &IssueMeta, actor: &str) -> bool {
    other.author == actor && !other.locked
}

/// One rewrite of another issue's mirror list that an edit needs.
struct Pair {
    other: u64,
    mirror: Mirror,
    linked: bool,
}

/// Refuses the edit when a caller below `Developer` would have it rewrite
/// the mirror list of an issue [`may_mirror_onto`] keeps from them. Checks
/// only the pairs whose other side disagrees, so re-saving an edit that
/// changes nothing elsewhere stays allowed. Reads the other issues missing
/// from `by_number` (a pair being removed isn't named by the edit).
async fn check_mirror_reach(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    actor: &str,
    pairs: &[Pair],
    by_number: &HashMap<u64, IssueMeta>,
    locale: Locale,
) -> Result<()> {
    let missing: Vec<u64> = pairs
        .iter()
        .map(|pair| pair.other)
        .filter(|other| !by_number.contains_key(other))
        .collect();
    let fetched: HashMap<u64, IssueMeta> =
        issues::get_issues_unfiltered(state.backend.as_ref(), &state.cipher, &target.uid, &missing)
            .await?
            .into_iter()
            .map(|other| (other.number, other))
            .collect();
    for pair in pairs {
        let Some(other) = by_number.get(&pair.other).or_else(|| fetched.get(&pair.other)) else {
            continue;
        };
        if pair.mirror.list(other).contains(&number) != pair.linked && !may_mirror_onto(other, actor) {
            bail!(DomainError::Forbidden(i18n::relation_other_issue_forbidden(
                locale, pair.other
            )));
        }
    }
    Ok(())
}

/// Refuses linking an issue whose own mirror list is already full: the
/// mirror write would otherwise push it past the cap its own edit form
/// enforces, and that form could then never be saved unchanged.
fn check_room(
    number: u64,
    list: &[u64],
    mirror: Mirror,
    by_number: &HashMap<u64, IssueMeta>,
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
/// its own get/CAS-put retry loop; whether it rewrote `other`. Writes
/// nothing when it already agrees, so re-saving an unchanged edit costs
/// reads only. With `restricted_to`, also writes nothing unless
/// [`may_mirror_onto`] still lets that actor in, so a lock set after
/// [`check_mirror_reach`] passed is not overwritten. Never fails the edit that
/// called it, whose own write has landed by then: a give-up is logged and
/// the pair left one-sided, which readers already tolerate.
async fn sync_mirror(
    state: &TrackerState,
    target: &TrackerTarget,
    other: u64,
    mirror: Mirror,
    number: u64,
    linked: bool,
    restricted_to: Option<&str>,
) -> bool {
    for attempt in 1..=MIRROR_MAX_RETRIES {
        let (issue, etag) = match issues::get_issue_unfiltered(
            state.backend.as_ref(),
            &state.cipher,
            &target.uid,
            other,
        )
        .await
        {
            Ok(found) => found,
            Err(e) => {
                tracing::warn!(target: "gitquarry_tracker::domain::issue", repo = %target.uid, issue = number, other, error = %without_contents(&e), "reading the other side of a dependency failed; the pair stays one-sided");
                return false;
            }
        };
        let Some(mut issue) = issue else {
            return false;
        };
        if mirror.list(&issue).contains(&number) == linked {
            return false;
        }
        if restricted_to.is_some_and(|actor| !may_mirror_onto(&issue, actor)) {
            tracing::warn!(target: "gitquarry_tracker::domain::issue", repo = %target.uid, issue = number, other, "the other side of a dependency was locked during the edit; the pair stays one-sided");
            return false;
        }
        let list = mirror.list_mut(&mut issue);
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
            Ok(Cas::Ok) => return true,
            Ok(Cas::Conflict) if attempt < MIRROR_MAX_RETRIES => crate::storage::cas_retry_backoff(attempt).await,
            Ok(Cas::Conflict) => break,
            Err(e) => {
                tracing::warn!(target: "gitquarry_tracker::domain::issue", repo = %target.uid, issue = number, other, error = %without_contents(&e), "writing the other side of a dependency failed; the pair stays one-sided");
                return false;
            }
        }
    }
    tracing::warn!(target: "gitquarry_tracker::domain::issue", repo = %target.uid, issue = number, other, "too many CAS conflicts on the other side of a dependency; the pair stays one-sided");
    false
}

/// [`check_new_parent`] and the levels of both kinds, for an `issue` that may
/// not be stored yet.
pub(super) async fn check_reparent(
    state: &TrackerState,
    target: &TrackerTarget,
    issue: &IssueMeta,
    parent: u64,
    locale: Locale,
) -> Result<()> {
    let parent = check_new_parent(state, target, issue.number, parent, locale).await?;
    super::levels::check_new_parent(state, target, issue, &parent, locale).await
}

/// What [`edit_relations`] checks an edit against and may have to rewrite.
struct Around {
    /// The edited issue, every issue the edit names, and the new parent's
    /// chain as far as a cycle check walks it.
    by_number: HashMap<u64, IssueMeta>,
    /// Issues whose `blocked_by` lists the edited issue.
    in_blocked_by: BTreeSet<u64>,
    /// Issues whose `blocks` lists the edited issue.
    in_blocks: BTreeSet<u64>,
    /// Issues of the repo that can't be parsed; any of them may belong in the
    /// three fields above.
    damaged: BTreeSet<u64>,
}

impl Around {
    fn listing(&self, mirror: Mirror) -> &BTreeSet<u64> {
        match mirror {
            Mirror::BlockedBy => &self.in_blocked_by,
            Mirror::Blocks => &self.in_blocks,
        }
    }
}

/// Every issue of the repo, read once.
async fn around_by_scan(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<Around> {
    let found = issues::scan_readable_issues_unfiltered(&state.backend, &state.cipher, &target.uid).await?;
    let all = found.issues;
    let listing = |mirror: Mirror| {
        all.iter()
            .filter(|other| mirror.list(other).contains(&number))
            .map(|other| other.number)
            .collect()
    };
    Ok(Around {
        in_blocked_by: listing(Mirror::BlockedBy),
        in_blocks: listing(Mirror::Blocks),
        by_number: all.into_iter().map(|issue| (issue.number, issue)).collect(),
        damaged: found.unreadable,
    })
}

/// Only the issues the edit names, the parent chain and the edited issue's
/// index entry; `None` when the index can't answer.
async fn around_by_index(
    state: &TrackerState,
    target: &TrackerTarget,
    issue: &IssueMeta,
    edit: &RelationsEdit<'_>,
) -> Result<Option<Around>> {
    let Some((links, unread)) = super::index::issue_links(state, target, issue).await else {
        return Ok(None);
    };
    if !unread.is_empty() {
        // One of them may list this issue, and the edit would leave that half
        // of the pair behind; the scan tells which edits are safe.
        return Ok(None);
    }
    let named: Vec<u64> = edit
        .parent
        .iter()
        .chain(edit.blocks)
        .chain(edit.blocked_by)
        // Those the edit may write without naming them: one damaged since the
        // index last saw it has to be found before anything is written.
        .chain(&issue.blocks)
        .chain(&issue.blocked_by)
        .chain(&links.listed_in_blocks)
        .chain(&links.listed_in_blocked_by)
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let found =
        issues::get_readable_issues_unfiltered(state.backend.as_ref(), &state.cipher, &target.uid, &named).await?;
    if !found.unreadable.is_empty() {
        return Ok(None);
    }
    let mut by_number: HashMap<u64, IssueMeta> = found.issues.into_iter().map(|other| (other.number, other)).collect();
    let number = issue.number;
    by_number.insert(number, issue.clone());
    if read_chain(state, target, number, edit.parent, &mut by_number)
        .await?
        .is_some()
    {
        return Ok(None);
    }
    Ok(Some(Around {
        by_number,
        in_blocked_by: links.listed_in_blocked_by,
        in_blocks: links.listed_in_blocks,
        damaged: BTreeSet::new(),
    }))
}

/// Sets `number`'s parent, dependencies and estimate, if `viewer` may see it: it
/// is [`DomainError::NotFound`] otherwise, as a missing one is. Every number named
/// must be an issue of `target` (the only collection consulted, so another
/// repo's issue can't be named), other than `number` itself, at most once
/// across both dependency lists, and a parent must not close a loop. A parent
/// other than the stored one must also fit the levels of both kinds
/// (`super::levels`).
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
/// While some issue of the repo can't be parsed, the only edit made is one
/// that does nothing but take links to such issues off `number` itself: it
/// writes no other issue, so whatever the damaged one holds is still there
/// once it is repaired. Any other is refused with [`DomainError::Invalid`]
/// naming the damaged issues, since one of them may hold the other half of a
/// pair the edit would have to rewrite.
///
/// Reads only the issues the edit names, their parent chain and the issue
/// index (`super::index`); when the index can't answer, every issue of the
/// repo once instead, which costs what the issue list does.
///
/// Unless `edit.is_moderator`, the edit is refused with
/// [`DomainError::Forbidden`], before anything is written, when it would
/// rewrite the mirror list of an issue the actor didn't open or that is
/// locked: otherwise anyone who can file an issue could change any other.
///
/// What changed is recorded on this issue's event thread, and each mirror
/// write on the other issue's thread, both with `edit.actor`, so either
/// timeline shows who linked them.
pub async fn edit_relations(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    edit: RelationsEdit<'_>,
    locale: Locale,
) -> Result<Cas> {
    if edit.estimate.is_some_and(|points| points > MAX_ISSUE_ESTIMATE) {
        bail!(DomainError::Invalid(i18n::estimate_out_of_range(
            locale,
            MAX_ISSUE_ESTIMATE
        )));
    }
    if edit.parent == Some(number) {
        bail!(DomainError::Invalid(i18n::relation_to_itself(locale)));
    }
    let mut named = BTreeSet::new();
    check_list(number, edit.blocks, &mut named, locale)?;
    check_list(number, edit.blocked_by, &mut named, locale)?;

    let (issue, etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, viewer, number).await?;
    let Some(mut issue) = issue else {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    };
    let around = match around_by_index(state, target, &issue, &edit).await? {
        Some(around) => around,
        None => around_by_scan(state, target, number).await?,
    };
    if !around.damaged.is_empty() {
        return damaged::unlink(state, target, issue, etag, &edit, &around, locale).await;
    }
    let by_number = &around.by_number;
    if !by_number.contains_key(&number) {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    }
    if let Some(missing) = edit.parent.iter().chain(&named).find(|n| !by_number.contains_key(n)) {
        bail!(DomainError::Invalid(i18n::relation_unknown_issue(locale, *missing)));
    }
    if let Some(parent) = edit.parent {
        check_parent(number, parent, by_number, locale)?;
        if issue.parent != Some(parent)
            && let Some(parent) = by_number.get(&parent)
        {
            super::levels::check_new_parent(state, target, &issue, parent, locale).await?;
        }
    }
    check_room(number, edit.blocks, Mirror::BlockedBy, by_number, locale)?;
    check_room(number, edit.blocked_by, Mirror::Blocks, by_number, locale)?;

    let pairs = |mirror: Mirror, ours: &[u64], new: &[u64]| -> BTreeSet<u64> {
        around
            .listing(mirror)
            .iter()
            .chain(ours)
            .chain(new)
            .copied()
            .filter(|other| *other != number)
            .collect()
    };
    let mirror_pairs: Vec<Pair> = pairs(Mirror::BlockedBy, &issue.blocks, edit.blocks)
        .into_iter()
        .map(|other| Pair {
            other,
            mirror: Mirror::BlockedBy,
            linked: edit.blocks.contains(&other),
        })
        .chain(
            pairs(Mirror::Blocks, &issue.blocked_by, edit.blocked_by)
                .into_iter()
                .map(|other| Pair {
                    other,
                    mirror: Mirror::Blocks,
                    linked: edit.blocked_by.contains(&other),
                }),
        )
        .collect();
    let restricted_to = (!edit.is_moderator).then_some(edit.actor);
    if let Some(actor) = restricted_to {
        check_mirror_reach(state, target, number, actor, &mirror_pairs, by_number, locale).await?;
    }

    let before = issue.clone();
    issue.parent = edit.parent;
    issue.blocks = edit.blocks.to_vec();
    issue.blocked_by = edit.blocked_by.to_vec();
    issue.estimate = edit.estimate;
    issue.updated_at = now_stamp();
    let marker = super::index::begin(state, target).await;
    let written = issues::put_issue(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &issue,
        etag.as_deref(),
    )
    .await;
    let mut changed = vec![number];
    let mut mirrored = Vec::new();
    if matches!(written, Ok(Cas::Ok)) {
        for pair in &mirror_pairs {
            if sync_mirror(
                state,
                target,
                pair.other,
                pair.mirror,
                number,
                pair.linked,
                restricted_to,
            )
            .await
            {
                changed.push(pair.other);
                mirrored.push(pair);
            }
        }
    }
    super::index::finish(state, target, marker, &changed).await;
    if matches!(written, Ok(Cas::Ok)) {
        super::events::record(state, target, number, edit.actor, super::events::diff(&before, &issue)).await;
        for pair in mirrored {
            let event = pair.mirror.event(number, pair.linked);
            super::events::record(state, target, pair.other, edit.actor, vec![event]).await;
        }
    }
    written
}
