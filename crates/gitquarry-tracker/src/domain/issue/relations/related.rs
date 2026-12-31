//! "Related to": a link between two issues with no effect on either, stored
//! apart from both (`storage::issue_links`).

use super::view::{IssueRef, issue_ref};
use super::{damaged, may_mirror_onto};
use crate::domain::DomainError;
use crate::domain::issue::events;
use crate::domain::issue::seen::Seen;
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_events::IssueEventKind;
use crate::storage::issue_links::{self, IssueLink};
use crate::storage::issues::{self, IssueMeta};
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::Viewer;
use std::collections::BTreeSet;

/// Per issue. Two edits at once may each pass the check and go one over it.
const MAX_RELATED: usize = 50;

pub struct RelatedEdit<'a> {
    /// Recorded on each link and on the history of both its issues.
    pub actor: &'a str,
    /// Whether `actor` is `Developer` or above on the repo. Without it both
    /// issues of a link that changes must be `actor`'s own and unlocked.
    pub is_moderator: bool,
    pub add: &'a [u64],
    pub remove: &'a [u64],
    /// Checks and answers as the edit would, and writes nothing.
    pub dry_run: bool,
}

/// The issues related to one.
#[derive(Debug)]
pub struct RelatedIssues {
    /// Lowest number first.
    pub issues: Vec<IssueRef>,
    /// Related issues missing from `issues` because they can't be parsed; zero
    /// for whoever doesn't see every issue.
    pub unreadable: usize,
}

/// The issues `links` relates to `number`.
fn others(links: &[(u64, u64)], number: u64) -> BTreeSet<u64> {
    links
        .iter()
        .filter_map(|&(low, high)| match number {
            _ if number == low => Some(high),
            _ if number == high => Some(low),
            _ => None,
        })
        .collect()
}

pub(super) async fn related_numbers(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
) -> Result<BTreeSet<u64>> {
    let links = issue_links::list_related(state.backend.as_ref(), &target.uid).await?;
    Ok(others(&links, number))
}

async fn read_refs(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    numbers: &BTreeSet<u64>,
) -> Result<RelatedIssues> {
    let numbers: Vec<u64> = numbers.iter().copied().collect();
    let found =
        issues::get_readable_issues(state.backend.as_ref(), &state.cipher, &target.uid, viewer, &numbers).await?;
    let states = crate::domain::issue::workflow_states(state, target).await?;
    Ok(RelatedIssues {
        issues: found
            .issues
            .iter()
            .filter_map(|issue| issue_ref(viewer, issue, &states))
            .collect(),
        unreadable: found.unreadable.len(),
    })
}

/// `None` if `number` doesn't exist or `viewer` may not see it.
pub async fn related(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
) -> Result<Option<RelatedIssues>> {
    let (issue, _etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, viewer, number).await?;
    if issue.is_none() {
        return Ok(None);
    }
    let numbers = related_numbers(state, target, number).await?;
    read_refs(state, target, viewer, &numbers).await.map(Some)
}

/// Each issue the edit names, at most once and never `number` itself.
fn check_named(number: u64, edit: &RelatedEdit<'_>, locale: Locale) -> Result<()> {
    if edit.add.len().max(edit.remove.len()) > MAX_RELATED {
        bail!(DomainError::Invalid(i18n::related_too_many(
            locale,
            number,
            MAX_RELATED
        )));
    }
    let mut seen = BTreeSet::new();
    for &other in edit.add.iter().chain(edit.remove) {
        if other == number {
            bail!(DomainError::Invalid(i18n::related_to_itself(locale)));
        }
        if !seen.insert(other) {
            bail!(DomainError::Invalid(i18n::related_named_twice(locale, other)));
        }
    }
    Ok(())
}

/// Relates `number` to `edit.add` and unrelates it from `edit.remove`, and
/// answers those that `viewer` may see it is related to afterwards. A link
/// already as asked for is left alone, so repeating an edit changes nothing.
///
/// The links to issues that `viewer` may not see are neither counted nor
/// changed, and naming one of those is naming a number that no issue has. A
/// link between a public issue and a confidential one is recorded on the history
/// of the confidential one alone.
///
/// The whole edit is checked before anything is written. Each link is then a
/// write of its own: when one fails the ones before it stay, and repeating the
/// edit finishes it.
///
/// # Errors
///
/// [`DomainError::NotFound`] if `number` doesn't exist or `viewer` may not see
/// it;
/// [`DomainError::Invalid`] for an issue to add that doesn't, one named twice,
/// `number` itself, or a link that would leave either issue with more than
/// [`MAX_RELATED`]; [`DomainError::Forbidden`] as [`RelatedEdit::is_moderator`]
/// says.
pub async fn edit_related(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    edit: RelatedEdit<'_>,
    locale: Locale,
) -> Result<RelatedIssues> {
    check_named(number, &edit, locale)?;
    let backend = state.backend.as_ref();
    let (issue, _etag) = issues::get_issue(backend, &state.cipher, &target.uid, viewer, number).await?;
    let Some(issue) = issue else {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    };
    let links = issue_links::list_related(backend, &target.uid).await?;
    let mut seen = Seen::new(state, target, viewer).with([issue.clone()]);
    let mut related = others(&links, number);
    seen.read(related.iter().chain(edit.add).copied()).await?;
    related.retain(|other| !seen.leaves_out(*other));
    let add: Vec<u64> = edit.add.iter().copied().filter(|n| !related.contains(n)).collect();
    let remove: Vec<u64> = edit.remove.iter().copied().filter(|n| related.contains(n)).collect();

    if viewer.sees_confidential() {
        let damaged: BTreeSet<u64> = add.iter().copied().filter(|n| seen.damaged().contains(n)).collect();
        if !damaged.is_empty() {
            bail!(damaged::refusal(&damaged, locale));
        }
    }
    if let Some(missing) = add.iter().find(|n| seen.get(**n).is_none()) {
        bail!(DomainError::Invalid(i18n::relation_unknown_issue(locale, *missing)));
    }
    if !edit.is_moderator {
        // Whose it is and whether it is locked can't be told.
        if let Some(&damaged) = remove.iter().find(|n| seen.damaged().contains(n)) {
            bail!(DomainError::Forbidden(i18n::related_forbidden(locale, damaged)));
        }
        let changed = add.iter().chain(&remove).filter_map(|n| seen.get(*n));
        let out_of_reach = |issue: &&IssueMeta| !may_mirror_onto(issue, edit.actor);
        if let Some(refused) = std::iter::once(&issue).chain(changed).find(out_of_reach) {
            bail!(DomainError::Forbidden(i18n::related_forbidden(locale, refused.number)));
        }
    }
    let over = (related.len() + add.len()).saturating_sub(remove.len()) > MAX_RELATED;
    let mut full = (over && !add.is_empty()).then_some(number);
    for &other in &add {
        let theirs = others(&links, other);
        if full.is_none() && theirs.len() >= MAX_RELATED {
            let (_, no_room) = seen.first(theirs.iter().copied(), MAX_RELATED - 1).await?;
            full = no_room.then_some(other);
        }
    }
    if let Some(full) = full {
        bail!(DomainError::Invalid(i18n::related_too_many(locale, full, MAX_RELATED)));
    }

    related.extend(&add);
    related.retain(|other| !remove.contains(other));
    if !edit.dry_run {
        // A damaged one may be confidential as well.
        let secret = |other: u64| seen.unfiltered(other).is_none_or(|other| other.confidential);
        let link = IssueLink {
            actor: edit.actor.to_string(),
            created_at: now_stamp(),
        };
        for &other in &remove {
            if issue_links::remove_related(backend, &state.cipher, &target.uid, number, other).await? {
                let event = |issue| vec![IssueEventKind::RelatedRemoved { issue }];
                if issue.confidential || !secret(other) {
                    events::record(state, target, number, edit.actor, event(other)).await;
                }
                if !issue.confidential || secret(other) {
                    events::record(state, target, other, edit.actor, event(number)).await;
                }
            }
        }
        for &other in &add {
            if issue_links::add_related(backend, &state.cipher, &target.uid, number, other, &link).await? {
                let event = |issue| vec![IssueEventKind::RelatedAdded { issue }];
                if issue.confidential || !secret(other) {
                    events::record(state, target, number, edit.actor, event(other)).await;
                }
                if !issue.confidential || secret(other) {
                    events::record(state, target, other, edit.actor, event(number)).await;
                }
            }
        }
    }
    read_refs(state, target, viewer, &related).await
}
