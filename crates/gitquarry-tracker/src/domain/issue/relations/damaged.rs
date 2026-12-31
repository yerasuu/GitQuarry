//! Editing relations while an issue of the repo can't be parsed.

use super::{Around, Mirror, RelationsEdit};
use crate::domain::DomainError;
use crate::domain::issue::{events, index};
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueMeta};
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use s3db::Cas;
use std::collections::BTreeSet;

pub(in crate::domain::issue) fn refusal(damaged: &BTreeSet<u64>, locale: Locale) -> DomainError {
    let numbers: Vec<String> = damaged.iter().map(|number| format!("#{number}")).collect();
    DomainError::Invalid(i18n::issue_damaged(locale, &numbers.join(", ")))
}

/// `edit` as far as it only takes damaged issues out of what `issue` itself
/// stores; see [`super::edit_relations`].
pub(super) async fn unlink(
    state: &TrackerState,
    target: &TrackerTarget,
    mut issue: IssueMeta,
    etag: Option<String>,
    edit: &RelationsEdit<'_>,
    around: &Around,
    locale: Locale,
) -> Result<Cas> {
    let damaged = &around.damaged;
    let number = issue.number;
    let dropped = |stored: &[u64], asked: &[u64]| -> BTreeSet<u64> {
        stored.iter().copied().filter(|n| !asked.contains(n)).collect()
    };
    // One that only the other issue of a pair lists is sent back by a page
    // that shows both sides, and stays where it is.
    let adds = |stored: &[u64], mirror: Mirror, asked: &[u64]| {
        asked
            .iter()
            .any(|n| !stored.contains(n) && !around.listing(mirror).contains(n))
    };
    let parent: Vec<u64> = issue
        .parent
        .filter(|_| edit.parent != issue.parent)
        .into_iter()
        .collect();
    let mut removed = dropped(&issue.blocks, edit.blocks);
    removed.extend(dropped(&issue.blocked_by, edit.blocked_by));
    removed.extend(&parent);
    if removed.is_empty()
        || !removed.is_subset(damaged)
        || edit.parent.is_some_and(|parent| issue.parent != Some(parent))
        || edit.estimate != issue.estimate
        || adds(&issue.blocks, Mirror::BlockedBy, edit.blocks)
        || adds(&issue.blocked_by, Mirror::Blocks, edit.blocked_by)
    {
        bail!(refusal(damaged, locale));
    }

    let before = issue.clone();
    issue.parent = edit.parent;
    issue.blocks.retain(|n| !removed.contains(n));
    issue.blocked_by.retain(|n| !removed.contains(n));
    // Any of them may be confidential. The event stays, as `events::list` leaves
    // it out for whoever may not see the issue it names.
    events::settle(&before, &mut issue, damaged);
    let marker = index::begin(state, target).await;
    let written = issues::put_issue(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &issue,
        etag.as_deref(),
    )
    .await;
    index::finish(state, target, marker, &[number]).await;
    if matches!(written, Ok(Cas::Ok)) {
        events::record(state, target, number, edit.actor, events::diff(&before, &issue)).await;
    }
    written
}
