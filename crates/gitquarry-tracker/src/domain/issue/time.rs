//! Time logged on an issue. Whoever sees the issue is told what it adds up to; who
//! logged what, when and why, only moderators and each person about their own.
//! Every function here finds the issue for its viewer first, so one they may not
//! see answers as one that was never filed, whatever is asked of its time.
//!
//! Nobody logs for somebody else, and no event is recorded: the thread would tell
//! everybody who worked and when.

use super::questions::{Actor, find_issue};
use super::{authors, write};
use crate::domain::{DomainError, milestone, validate_text};
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::issue_time::{self, ReadTime, TimeEntry, TimeKey};
use crate::storage::issues::{self, IssueMeta};
use crate::storage::scan::is_undecodable;
use anyhow::{Result, bail};
use gitquarry_config::TIME_READER_FLOOR;
use gitquarry_i18n::Locale;
use gitquarry_wire::time::now_stamp;
use gitquarry_wire::tracker::{MAX_ISSUE_TIME_ENTRIES, MAX_TIME_ENTRY_MINUTES, MAX_TIME_NOTE_BYTES, TimeQuery, Viewer};
use gitquarry_wire::without_contents;
use s3db::Cas;
use std::collections::BTreeSet;
use std::sync::Arc;

/// One entry of one issue, by the id a listing gives it.
#[derive(Debug, Clone, Copy)]
pub struct TimeRef<'a> {
    pub issue: u64,
    pub id: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggedTime {
    /// Empty for one that a dry run didn't store.
    pub id: String,
    /// The default one if [`Self::damaged`].
    pub entry: TimeEntry,
    /// It can't be parsed, so nothing is known of it but its id. Only of one that was
    /// deleted.
    pub damaged: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct NewTime<'a> {
    pub minutes: u32,
    /// `YYYY-MM-DD`.
    pub day: &'a str,
    pub note: &'a str,
    /// Checks all that the write does, but for the floor, and stores nothing.
    pub dry_run: bool,
}

/// What is `None` stays as it is.
#[derive(Debug, Default, Clone, Copy)]
pub struct TimeEdit<'a> {
    pub minutes: Option<u32>,
    pub day: Option<&'a str>,
    pub note: Option<&'a str>,
    /// As [`NewTime::dry_run`].
    pub dry_run: bool,
}

/// What a viewer may be told of the time of an issue.
#[derive(Debug)]
pub struct IssueTime {
    /// Minutes, by everybody.
    pub spent: u64,
    /// `None` too for an issue that can't be parsed.
    pub estimate: Option<u32>,
    /// In the order they were logged.
    pub entries: Vec<LoggedTime>,
    /// Entries that can't be parsed, which `spent` lacks.
    pub unreadable: usize,
    /// Their ids, for a moderator, who may delete them.
    pub unreadable_ids: Vec<String>,
}

fn validate(minutes: Option<u32>, day: Option<&str>, note: Option<&str>, locale: Locale) -> Result<()> {
    if minutes.is_some_and(|minutes| !(1..=MAX_TIME_ENTRY_MINUTES).contains(&minutes)) {
        bail!(DomainError::Invalid(i18n::time_out_of_range(
            locale,
            MAX_TIME_ENTRY_MINUTES
        )));
    }
    // Tomorrow is let through: east of UTC it may be today already.
    if day.is_some_and(|day| !milestone::is_iso_date(day) || day > milestone::tomorrow().as_str()) {
        bail!(DomainError::Invalid(i18n::time_invalid_day(locale)));
    }
    note.map_or(Ok(()), |note| validate_text("note", note, MAX_TIME_NOTE_BYTES))
}

async fn is_assigned(state: &TrackerState, issue: &IssueMeta, actor: &Actor) -> Result<bool> {
    for signature in issue.assigned() {
        if authors::is_of(state, signature, &actor.person.username, Some(&actor.person.uid)).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn keys_of_issue(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<Vec<TimeKey>> {
    let mut keys = issue_time::list_keys(state.backend.as_ref(), &target.uid).await?;
    keys.retain(|key| key.issue == number);
    Ok(keys)
}

fn check_limit(entries: usize, locale: Locale) -> Result<()> {
    if entries > MAX_ISSUE_TIME_ENTRIES {
        bail!(DomainError::LimitReached(i18n::time_too_many(
            locale,
            MAX_ISSUE_TIME_ENTRIES
        )));
    }
    Ok(())
}

/// Logs time of `actor`'s own on issue `number`, open or closed, locked or not:
/// nothing is said to anybody who could be kept from answering.
///
/// The limit holds with others logging at the same time too: whoever finds it
/// passed after writing takes their own entry back, which may refuse more than one
/// of those that raced for the last place.
///
/// # Errors
///
/// [`DomainError::NotFound`] for an issue that is missing or that `viewer` may not
/// see, [`DomainError::Forbidden`] unless `actor` is a moderator or assigned to the
/// issue, [`DomainError::Invalid`] for minutes, a day or a note out of bounds,
/// [`DomainError::LimitReached`] past [`MAX_ISSUE_TIME_ENTRIES`], and
/// [`DomainError::ReaderFloor`] if nothing but the bucket's floor is in the way.
pub async fn log(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    actor: &Actor,
    new: NewTime<'_>,
    locale: Locale,
) -> Result<LoggedTime> {
    validate(Some(new.minutes), Some(new.day), Some(new.note), locale)?;
    let issue = find_issue(state, target, viewer, number, locale).await?;
    if !actor.is_moderator && !is_assigned(state, &issue, actor).await? {
        bail!(DomainError::Forbidden(i18n::time_log_forbidden(locale)));
    }
    let before = keys_of_issue(state, target, number).await?;
    check_limit(before.len() + 1, locale)?;
    let entry = TimeEntry {
        person: actor.person.clone(),
        minutes: new.minutes,
        day: new.day.to_string(),
        note: new.note.to_string(),
        created_at: now_stamp(),
        edited_at: None,
    };
    if new.dry_run {
        return Ok(LoggedTime {
            id: String::new(),
            entry,
            damaged: false,
        });
    }
    write::require_reader_floor(state, TIME_READER_FLOOR, "time entry on an issue").await?;
    let backend = state.backend.as_ref();
    let key = issue_time::add(backend, &state.cipher, &target.uid, number, &entry).await?;
    // The entry is stored: an error from here on would have it logged twice.
    let raced = match keys_of_issue(state, target, number).await {
        Ok(now) => {
            let known: BTreeSet<&TimeKey> = before.iter().collect();
            let new = now.iter().filter(|key| !known.contains(key)).count();
            check_limit(before.len() + new, locale)
        }
        Err(e) => {
            tracing::warn!(target: "gitquarry_tracker::domain::issue", repo = %target.uid, issue = number, error = %without_contents(&e), "couldn't count the time entries again after adding one");
            Ok(())
        }
    };
    if let Err(refusal) = raced {
        issue_time::remove(backend, &target.uid, &key).await?;
        return Err(refusal);
    }
    Ok(LoggedTime {
        id: key.id().to_string(),
        entry,
        damaged: false,
    })
}

/// An entry that [`find`] may tell of.
enum Found {
    Entry(TimeEntry, Option<String>),
    /// It can't be parsed, so nobody can tell whose it is.
    Damaged,
}

/// The entry at `at`, if `actor` may read it, and its etag. A damaged one is there
/// for a moderator alone.
///
/// # Errors
///
/// [`DomainError::NotFound`] for the issue before anything of the entry, and for
/// somebody else's entry unless `actor` is a moderator: that it is there is part of
/// what they aren't told.
async fn find(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    at: TimeRef<'_>,
    actor: &Actor,
    locale: Locale,
) -> Result<(TimeKey, Found)> {
    find_issue(state, target, viewer, at.issue, locale).await?;
    if let Some(key) = TimeKey::new(at.issue, at.id) {
        match issue_time::get(state.backend.as_ref(), &state.cipher, &target.uid, &key).await {
            Ok((Some(entry), etag)) if actor.is_moderator || actor.is(&entry.person) => {
                return Ok((key, Found::Entry(entry, etag)));
            }
            Ok(_) => {}
            Err(e) if is_undecodable(&e) => {
                if actor.is_moderator {
                    return Ok((key, Found::Damaged));
                }
            }
            Err(e) => return Err(e),
        }
    }
    bail!(DomainError::NotFound(i18n::time_not_found(locale, at.issue)))
}

/// Changes an entry of `actor`'s own, whether or not they could still log one.
/// Nothing is written if it already reads as asked.
///
/// # Errors
///
/// [`DomainError::NotFound`] as [`log`], for no such entry and for somebody else's or
/// a damaged one, which a moderator is told is [`DomainError::Forbidden`],
/// [`DomainError::Invalid`] as [`log`], and [`DomainError::Conflict`] if the entry
/// changed or was deleted meanwhile.
pub async fn edit(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    at: TimeRef<'_>,
    actor: &Actor,
    edit: TimeEdit<'_>,
    locale: Locale,
) -> Result<LoggedTime> {
    validate(edit.minutes, edit.day, edit.note, locale)?;
    let (key, before, etag) = match find(state, target, viewer, at, actor, locale).await? {
        (key, Found::Entry(before, etag)) if actor.is(&before.person) => (key, before, etag),
        (_, Found::Entry(..) | Found::Damaged) => bail!(DomainError::Forbidden(i18n::time_edit_forbidden(locale))),
    };
    let mut entry = before.clone();
    if let Some(minutes) = edit.minutes {
        entry.minutes = minutes;
    }
    if let Some(day) = edit.day {
        entry.day = day.to_string();
    }
    if let Some(note) = edit.note {
        entry.note = note.to_string();
    }
    if entry != before {
        entry.edited_at = Some(now_stamp());
        if !edit.dry_run {
            let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
            match issue_time::put(backend, cipher, &target.uid, &key, &entry, etag.as_deref()).await? {
                Cas::Ok => {}
                Cas::Conflict => bail!(DomainError::Conflict(i18n::time_changed(locale))),
            }
        }
    }
    Ok(LoggedTime {
        id: key.id().to_string(),
        entry,
        damaged: false,
    })
}

/// Deletes an entry of `actor`'s own or, for a moderator, anybody's and those that
/// can't be parsed, and gives it as it was read.
///
/// # Errors
///
/// [`DomainError::NotFound`] as [`edit`], a moderator finding every entry.
pub async fn delete(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    at: TimeRef<'_>,
    actor: &Actor,
    dry_run: bool,
    locale: Locale,
) -> Result<LoggedTime> {
    let (key, found) = find(state, target, viewer, at, actor, locale).await?;
    if !dry_run {
        issue_time::delete(state.backend.as_ref(), &state.cipher, &target.uid, &key).await?;
    }
    let id = key.id().to_string();
    Ok(match found {
        Found::Entry(entry, _etag) => LoggedTime {
            id,
            entry,
            damaged: false,
        },
        Found::Damaged => LoggedTime {
            id,
            entry: TimeEntry::default(),
            damaged: true,
        },
    })
}

/// Every entry of issue `number`, whoever asks: for [`list`], which settles who is
/// told of them.
///
/// # Errors
///
/// An entry that can't be read or decrypted.
pub async fn entries_of(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<Arc<ReadTime>> {
    let keys = keys_of_issue(state, target, number).await?;
    let read = issue_time::read(state.backend.as_ref(), &state.cipher, &target.uid, &keys).await?;
    Ok(Arc::new(read))
}

/// The time of issue `number`, with the entries that `reader` may read; `None` if
/// the issue doesn't exist or `viewer` may not see it.
///
/// `entries` are [`entries_of`] it or what a caller kept of them, awaited only once
/// `viewer` is known to see the issue as it is now.
///
/// # Errors
///
/// The issue can't be read, or what `entries` fails with.
pub async fn list(
    state: &TrackerState,
    target: &TrackerTarget,
    viewer: &Viewer,
    number: u64,
    reader: &TimeQuery,
    entries: impl Future<Output = Result<Arc<ReadTime>>>,
) -> Result<Option<IssueTime>> {
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let found = issues::get_readable_issues(backend, cipher, &target.uid, viewer, &[number]).await?;
    if found.is_empty() {
        return Ok(None);
    }
    let read = entries.await?;
    let spent = read
        .entries
        .iter()
        .fold(0u64, |sum, (_key, entry)| sum.saturating_add(u64::from(entry.minutes)));
    let own = reader.uid.as_ref().filter(|uid| !uid.is_empty());
    let entries = read
        .entries
        .iter()
        .filter(|(_key, entry)| reader.is_moderator || own == Some(&entry.person.uid))
        .map(|(key, entry)| LoggedTime {
            id: key.id().to_string(),
            entry: entry.clone(),
            damaged: false,
        })
        .collect();
    let unreadable_ids = match reader.is_moderator {
        true => read.unreadable.iter().map(|key| key.id().to_string()).collect(),
        false => Vec::new(),
    };
    Ok(Some(IssueTime {
        spent,
        estimate: found.issues.first().and_then(|issue| issue.time_estimate),
        entries,
        unreadable: read.unreadable.len(),
        unreadable_ids,
    }))
}
