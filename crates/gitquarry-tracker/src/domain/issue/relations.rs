//! An issue's parent, dependencies and estimate.

use super::now_stamp;
use crate::domain::DomainError;
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueMeta};
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use s3db::Cas;
use std::collections::{BTreeSet, HashMap};

/// Per list. Every entry is a link on two issue pages and a mirror write
/// when saved, so the cap bounds both.
const MAX_DEPENDENCIES: usize = 50;

/// How far any walk up a parent chain goes, when validating a new parent and
/// when building a breadcrumb.
const MAX_PARENT_DEPTH: usize = 32;

const MAX_ESTIMATE: u32 = 1000;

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

/// Sets `number`'s parent, dependencies and estimate. Every number named
/// must be an issue of `target` (the only collection consulted, so another
/// repo's issue can't be named), other than `number` itself, at most once
/// across both dependency lists, and a parent must not close a loop.
///
/// Reads every issue of the repo once to validate against, so it costs what
/// the issue list does.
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

    let (issue, etag) = issues::get_issue(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
    let Some(mut issue) = issue else {
        bail!(DomainError::NotFound(i18n::issue_not_found(locale, number)));
    };
    issue.parent = edit.parent;
    issue.blocks = edit.blocks.to_vec();
    issue.blocked_by = edit.blocked_by.to_vec();
    issue.estimate = edit.estimate;
    issue.updated_at = now_stamp();
    issues::put_issue(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &issue,
        etag.as_deref(),
    )
    .await
}
