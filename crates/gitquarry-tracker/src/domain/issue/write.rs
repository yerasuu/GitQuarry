//! The one write an edit of an issue's fields ends in, and everything that
//! follows from who may see the issue before and after it: who takes part in a
//! confidential one, where its links are stored and what is counted.

use super::relations::{Moved, sync_moved};
use super::{events, index, notices, publish, relations, workflow_states};
use crate::domain::{DomainError, milestone};
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issues::{self, IssueMeta};
use anyhow::{Result, bail};
use gitquarry_config::{CONFIDENTIAL_READER_FLOOR, TIME_READER_FLOOR};
use gitquarry_i18n::Locale;
use gitquarry_wire::Uid;
use gitquarry_wire::authorship::Whose;
use gitquarry_wire::tracker::Viewer;
use s3db::Cas;
use std::collections::{BTreeMap, BTreeSet};

/// An edit whose fields are checked, ready to be written.
pub(super) struct Edit<'a> {
    pub(super) viewer: &'a Viewer,
    pub(super) actor: &'a str,
    /// The issue as read, with its etag.
    pub(super) before: &'a IssueMeta,
    pub(super) etag: Option<&'a str>,
    /// The version whoever makes it was shown, which taking the mark off needs.
    pub(super) confirmed: Option<&'a str>,
}

/// Writes `after` over `edit.before` and records what changed.
///
/// Marking an issue as confidential takes every trace of it off the public ones
/// that the tracker can: it leaves its milestone's counters before the write, which
/// are counted again after it, and its dependencies are stored in it alone after it. Taking the mark off
/// does the opposite, and moves what it stores of another confidential issue to
/// that one before anybody can read it here.
///
/// # Errors
///
/// [`DomainError::Forbidden`] for a change that only whoever sees every
/// confidential issue may make, [`DomainError::ReaderFloor`] for a mark or a time
/// estimate that the bucket isn't ready for, what [`publish::check_confirmed`] refuses,
/// or a failed core or storage call. `Ok(Cas::Conflict)` means the issue changed since it
/// was read, or its thread if it was to be published, and it wasn't written.
pub(super) async fn write(
    state: &TrackerState,
    target: &TrackerTarget,
    edit: Edit<'_>,
    mut after: IssueMeta,
    locale: Locale,
) -> Result<Cas> {
    let Edit {
        viewer,
        actor,
        before,
        etag,
        confirmed,
    } = edit;
    let number = before.number;
    check_may_change(viewer, before, &after, locale)?;
    if before.confidential && !after.confidential {
        publish::check_confirmed(state, target, viewer, before, confirmed, locale).await?;
    }
    after.assignee_uids = assignee_uids(state, before, &after.assignees).await?;
    after.readers = readers(state, before, &after).await?;
    let marked = before.confidential != after.confidential;
    let states = if before.milestone != after.milestone || (marked && after.milestone.is_some()) {
        Some(workflow_states(state, target).await?)
    } else {
        None
    };
    let counted = |issue: &IssueMeta| {
        let states = states.as_deref()?;
        milestone::counted_in(issue, states)
    };
    let (from, to) = (counted(before), counted(&after));
    let secret = relations::secret_parents(state, target, before, &after).await?;
    let events = events::settle(before, &mut after, &secret);
    let moved = if marked {
        relations::move_links(state, target, before, &mut after).await?
    } else {
        Moved::default()
    };
    let hides = marked && after.confidential;
    if hides {
        require_reader_floor(state, CONFIDENTIAL_READER_FLOOR, "confidential issue").await?;
    }
    if after.time_estimate.is_some() && after.time_estimate != before.time_estimate {
        require_reader_floor(state, TIME_READER_FLOOR, "time estimate").await?;
    }

    let indexed = !moved.is_empty() || index::own_links(&after) != index::own_links(before);
    let marker = if indexed {
        index::begin(state, target).await
    } else {
        None
    };
    if hides {
        milestone::move_counts(state, target, number, from, None).await;
    }
    let cas = write_with_links(state, target, before, &after, etag, &moved, locale).await;
    if indexed {
        let changed: Vec<u64> = std::iter::once(number).chain(moved.others()).collect();
        index::finish(state, target, marker, &changed).await;
    }
    // After an error the write may have landed, and a counter left one short
    // tells of nothing until the next recount.
    let cas = cas?;
    if let Some((milestone, _open)) = from.filter(|_| hides) {
        // Whoever counted the issues between the two writes has put this one back.
        // And after a lost one it isn't just one more: the edit that won may be the
        // same one, or have moved the issue.
        if let Err(e) = milestone::recount(state, target, milestone).await {
            tracing::warn!(target: "gitquarry_tracker::milestone", number = milestone,
                error = %gitquarry_wire::without_contents(&e), "couldn't recount a milestone after marking an issue on it");
        }
    }
    if cas == Cas::Ok {
        events::record(state, target, number, actor, events).await;
        if !hides {
            milestone::move_counts(state, target, number, from, to).await;
        }
        let news = notices::News::of_issue(before, &after);
        notices::announce(state, target, number, (actor, None), news);
    }
    Ok(cas)
}

/// Refuses to store `what` in a bucket that a release older than data revision
/// `needed`, which knows nothing of it, can still open. To be called once everything else about the request has been
/// checked and before anything is written: core answers it by raising the floor,
/// which can't be undone, and repeating the request.
///
/// # Errors
///
/// [`DomainError::ReaderFloor`] if the floor is too low; or it can't be read.
pub(super) async fn require_reader_floor(state: &TrackerState, needed: u32, what: &str) -> Result<()> {
    let floor = gitquarry_config::reader_floor(state.backend.as_ref(), &state.cipher).await?;
    if floor < needed {
        bail!(DomainError::ReaderFloor(format!(
            "the bucket's reader floor is {floor} and a {what} needs {needed}"
        )));
    }
    Ok(())
}

async fn write_with_links(
    state: &TrackerState,
    target: &TrackerTarget,
    before: &IssueMeta,
    after: &IssueMeta,
    etag: Option<&str>,
    moved: &Moved,
    locale: Locale,
) -> Result<Cas> {
    for pair in &moved.first {
        sync_moved(state, target, before, pair, locale).await?;
    }
    let cas = issues::put_issue(state.backend.as_ref(), &state.cipher, &target.uid, after, etag).await?;
    if cas == Cas::Ok {
        for pair in &moved.then {
            // Every reader takes the union of both halves and leaves out those
            // that name a confidential issue, so one that stays is only untidy.
            if let Err(e) = sync_moved(state, target, after, pair, locale).await {
                tracing::warn!(target: "gitquarry_tracker::domain::issue", repo = %target.uid, issue = before.number,
                    error = %gitquarry_wire::without_contents(&e), "moving the other side of a dependency failed");
            }
        }
    }
    Ok(cas)
}

/// Marking an issue, taking the mark off and choosing who is assigned to a
/// confidential one all decide who may read it.
fn check_may_change(viewer: &Viewer, before: &IssueMeta, after: &IssueMeta, locale: Locale) -> Result<()> {
    if viewer.sees_confidential() {
        return Ok(());
    }
    if before.confidential != after.confidential {
        bail!(DomainError::Forbidden(i18n::issue_mark_forbidden(locale)));
    }
    let people = |issue: &IssueMeta| issue.assignees.iter().cloned().collect::<BTreeSet<_>>();
    if after.confidential && people(before) != people(after) {
        bail!(DomainError::Forbidden(i18n::issue_assign_forbidden(locale)));
    }
    Ok(())
}

/// [`IssueMeta::assignee_uids`] once `before` is assigned to `assignees`. A name
/// that was there already keeps what was stored of it, or nothing: who has it now
/// may not be who was assigned.
pub(super) async fn assignee_uids(
    state: &TrackerState,
    before: &IssueMeta,
    assignees: &[String],
) -> Result<BTreeMap<String, Uid>> {
    let mut uids = BTreeMap::new();
    for name in assignees {
        let uid = if before.assignees.contains(name) {
            before.assignee_uids.get(name).cloned()
        } else {
            state.core.account(name).await?.map(|account| account.uid)
        };
        if let Some(uid) = uid.filter(|uid| !uid.is_empty()) {
            uids.insert(name.clone(), uid);
        }
    }
    Ok(uids)
}

/// The accounts for [`IssueMeta::readers`] once `before` is `after`.
///
/// A name is not proof of who it was given to: after an account is deleted
/// anybody may take it. So whoever this very edit assigns is let in, being an
/// account that exists now and that the actor chose, and the names that were
/// there already are only if the account is known to be the one meant: one that
/// was a reader, or, on an issue marked now, one that takes part in it by
/// [`IssueMeta::participants`].
async fn readers(state: &TrackerState, before: &IssueMeta, after: &IssueMeta) -> Result<Vec<Uid>> {
    if !after.confidential {
        return Ok(Vec::new());
    }
    if before.confidential && before.assignees == after.assignees {
        return Ok(before.readers.clone());
    }
    let mut readers = Vec::with_capacity(after.assignees.len() + 1);
    let names: BTreeSet<&String> = std::iter::once(&after.author).chain(&after.assignees).collect();
    for name in names {
        let Some(account) = state.core.account(name).await? else {
            continue;
        };
        let assigned = after.assignees.contains(name);
        let account = account.called(name);
        let admitted = if assigned && !before.assignees.contains(name) {
            true
        } else if before.confidential {
            // An author newer than the issue got in by being assigned to it.
            before.readers.contains(account.uid) && (assigned || before.signature().whose(&account) != Whose::Others)
        } else {
            after.participants().any(|signature| signature.is_of(&account))
        };
        if admitted && !account.uid.is_empty() {
            readers.push(account.uid.clone());
        }
    }
    Ok(readers)
}

/// [`IssueMeta::readers`] of a confidential issue being filed by `viewer`, whose
/// assignees have all been checked.
///
/// # Errors
///
/// [`DomainError::Forbidden`] if `viewer` is no account, or assigns somebody
/// without seeing every confidential issue; or a failed call to core.
pub(super) async fn first_readers(
    state: &TrackerState,
    viewer: &Viewer,
    assignees: &[String],
    locale: Locale,
) -> Result<Vec<Uid>> {
    let Some(author) = viewer.uid() else {
        bail!(DomainError::Forbidden(i18n::issue_mark_forbidden(locale)));
    };
    if !assignees.is_empty() && !viewer.sees_confidential() {
        bail!(DomainError::Forbidden(i18n::issue_assign_forbidden(locale)));
    }
    let mut readers = vec![author.clone()];
    for name in assignees {
        if let Some(account) = state.core.account(name).await?
            && !account.uid.is_empty()
            && !readers.contains(&account.uid)
        {
            readers.push(account.uid);
        }
    }
    Ok(readers)
}
