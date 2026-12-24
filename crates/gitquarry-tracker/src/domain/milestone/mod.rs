//! Every mutation of a [`crate::storage::milestones::MilestoneMeta`] goes
//! through here — same `domain`/`web` boundary [`crate::domain::issue`]'s
//! doc comment describes: transport-agnostic, `anyhow::Result`, no CSRF/
//! session/audit concerns, those stay in `webui::repo::milestones`.
//!
//! A milestone has no comments/assignees of its own — just a title, an
//! optional description and due date, and a status. An issue points at a
//! milestone by number ([`crate::storage::issues::IssueMeta::milestone`]).
//! Unlike a label or an assignee, a milestone *does* carry a back-reference:
//! [`MilestoneMeta::open_issues`]/`closed_issues`, maintained incrementally
//! by [`bump_counts`] from `domain::issue::edit` (milestone reassignment)
//! and `domain::issue::transition` (status change), and recomputed from the
//! issues by [`recount`]/[`reconcile`] when they have drifted.

use crate::domain::{DomainError, check_version, validate_line, validate_text};
use crate::i18n;
use crate::state::{TrackerState, TrackerTarget};
use crate::storage::milestones::{self, MilestoneMeta, MilestoneStatus};
use anyhow::{Result, bail};
use gitquarry_i18n::Locale;
use gitquarry_wire::PartialListing;
use gitquarry_wire::time::now_stamp;
use s3db::Cas;

mod counts;
mod date;

pub use counts::{bump_counts, reconcile, recount};
pub use date::{is_iso_date, is_overdue, today};

/// Same cap as an issue title: both are one heading-sized line.
const MAX_TITLE_BYTES: usize = 256;

/// The milestones page renders every milestone's description at once, so
/// the cap is per milestone times however many a repo has; a quarter of an
/// issue body still fits a long release plan.
const MAX_DESCRIPTION_BYTES: usize = 16 * 1024;

/// Returns the trimmed title, due date and start date, an empty date meaning
/// none. A due date must be a real `YYYY-MM-DD` day, except `unchanged`: the
/// value the milestone already stores, which an edit of another field
/// resubmits as it was and which may be free text from before validation.
/// A start date is always validated, and may not fall after a due date that
/// is itself a date (free-text ones can't be compared).
fn validate_fields(
    title: &str,
    description: &str,
    due_date: &str,
    start_date: &str,
    unchanged: Option<&str>,
    locale: Locale,
) -> Result<(String, String, String)> {
    let title = validate_line("milestone title", title, MAX_TITLE_BYTES)?;
    validate_text("milestone description", description, MAX_DESCRIPTION_BYTES)?;
    let due_date = due_date.trim();
    if !due_date.is_empty() && unchanged != Some(due_date) && !is_iso_date(due_date) {
        bail!(DomainError::Invalid(i18n::invalid_due_date(locale)));
    }
    let start_date = start_date.trim();
    if !start_date.is_empty() {
        if !is_iso_date(start_date) {
            bail!(DomainError::Invalid(i18n::invalid_start_date(locale)));
        }
        if is_iso_date(due_date) && start_date > due_date {
            bail!(DomainError::Invalid(i18n::start_after_due(locale)));
        }
    }
    Ok((title, due_date.to_string(), start_date.to_string()))
}

pub async fn create(
    state: &TrackerState,
    target: &TrackerTarget,
    title: &str,
    description: &str,
    due_date: &str,
    start_date: &str,
) -> Result<MilestoneMeta> {
    let (title, due_date, start_date) = validate_fields(title, description, due_date, start_date, None, Locale::En)?;
    let number = milestones::next_milestone_number(state.backend.as_ref(), &state.cipher, &target.uid).await?;
    let stamp = now_stamp();
    let milestone = MilestoneMeta {
        number,
        title,
        description: description.to_string(),
        due_date,
        start_date,
        status: MilestoneStatus::Open,
        open_issues: 0,
        closed_issues: 0,
        created_at: stamp.clone(),
        updated_at: stamp,
    };
    let cas = milestones::put_milestone(state.backend.as_ref(), &state.cipher, &target.uid, &milestone, None).await?;
    if cas != Cas::Ok {
        bail!("milestone number collision — the counter is supposed to guarantee this never happens");
    }
    Ok(milestone)
}

/// An opaque token for what [`edit`] replaces (title, description and
/// dates), what [`MilestoneEdit::expected_version`] is checked against.
/// Unlike an issue's, it is not the storage etag: the issue counters live in
/// the same object and move whenever an issue on the milestone opens,
/// closes or is reassigned, which would refuse edits nobody else made.
pub fn version(milestone: &MilestoneMeta) -> String {
    use sha2::Digest;
    use std::fmt::Write;
    // A JSON array keeps the field boundaries, so moving text from one field
    // to the next changes the hash.
    let fields = serde_json::json!([
        milestone.title,
        milestone.description,
        milestone.due_date,
        milestone.start_date
    ]);
    let digest = sha2::Sha256::digest(fields.to_string().as_bytes());
    digest.iter().fold(String::with_capacity(64), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

pub async fn get(state: &TrackerState, target: &TrackerTarget, number: u64) -> Result<Option<MilestoneMeta>> {
    let (milestone, _etag) =
        milestones::get_milestone(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
    Ok(milestone)
}

/// What [`edit`] writes: all of it replaces what is stored.
#[derive(Debug, Clone, Copy)]
pub struct MilestoneEdit<'a> {
    pub title: &'a str,
    pub description: &'a str,
    pub due_date: &'a str,
    pub start_date: &'a str,
    /// The [`version`] the edit was made against, not written; `None` skips
    /// the check.
    pub expected_version: Option<&'a str>,
}

/// Title/description/dates, changed together in a single get-etag/
/// mutate/CAS-put. `status` doesn't move through here; [`close`]/[`reopen`]
/// stay the only way to change it.
///
/// # Errors
///
/// [`DomainError::Conflict`] when `fields.expected_version` is set and is
/// not the milestone's current [`version`].
pub async fn edit(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    fields: MilestoneEdit<'_>,
    locale: Locale,
) -> Result<Cas> {
    let MilestoneEdit {
        title,
        description,
        due_date,
        start_date,
        expected_version,
    } = fields;
    let (milestone, etag) =
        milestones::get_milestone(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
    let Some(mut milestone) = milestone else {
        bail!(DomainError::NotFound(i18n::milestone_not_found(locale, number)));
    };
    check_version(expected_version, Some(&version(&milestone)), locale)?;
    let (title, due_date, start_date) = validate_fields(
        title,
        description,
        due_date,
        start_date,
        Some(&milestone.due_date),
        locale,
    )?;
    milestone.title = title;
    milestone.description = description.to_string();
    milestone.due_date = due_date;
    milestone.start_date = start_date;
    milestone.updated_at = now_stamp();
    milestones::put_milestone(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &milestone,
        etag.as_deref(),
    )
    .await
}

/// Dated milestones first, by date; the sort is stable, so undated ones keep
/// the storage order, newest-first.
fn due_order(milestone: &MilestoneMeta) -> (bool, &str) {
    if is_iso_date(&milestone.due_date) {
        (false, &milestone.due_date)
    } else {
        (true, "")
    }
}

/// Every milestone on `target`, open and closed both, soonest due date
/// first. Undated ones, and those whose stored due date predates validation
/// and isn't a date, come last, newest-first. For showing them: one that
/// can't be parsed is only counted, see [`milestones::list_readable_milestones`].
pub async fn list(state: &TrackerState, target: &TrackerTarget) -> Result<PartialListing<MilestoneMeta>> {
    let mut all = milestones::list_readable_milestones(&state.backend, &state.cipher, &target.uid).await?;
    all.items.sort_by(|a, b| due_order(a).cmp(&due_order(b)));
    Ok(all)
}

/// `Err` if `number` doesn't exist or isn't currently in `expected` status —
/// same shape as `domain::issue::transition`.
async fn transition(
    state: &TrackerState,
    target: &TrackerTarget,
    number: u64,
    expected: MilestoneStatus,
    next: MilestoneStatus,
    locale: Locale,
) -> Result<Cas> {
    let (milestone, etag) =
        milestones::get_milestone(state.backend.as_ref(), &state.cipher, &target.uid, number).await?;
    let Some(mut milestone) = milestone else {
        bail!(DomainError::NotFound(i18n::milestone_not_found(locale, number)));
    };
    if milestone.status != expected {
        bail!(DomainError::Invalid(i18n::milestone_wrong_status(locale)));
    }
    milestone.status = next;
    milestone.updated_at = now_stamp();
    milestones::put_milestone(
        state.backend.as_ref(),
        &state.cipher,
        &target.uid,
        &milestone,
        etag.as_deref(),
    )
    .await
}

pub async fn close(state: &TrackerState, target: &TrackerTarget, number: u64, locale: Locale) -> Result<Cas> {
    transition(
        state,
        target,
        number,
        MilestoneStatus::Open,
        MilestoneStatus::Closed,
        locale,
    )
    .await
}

pub async fn reopen(state: &TrackerState, target: &TrackerTarget, number: u64, locale: Locale) -> Result<Cas> {
    transition(
        state,
        target,
        number,
        MilestoneStatus::Closed,
        MilestoneStatus::Open,
        locale,
    )
    .await
}
