//! Time logged on issues, and what it adds up to.

use super::{QuestionActor, QuestionPersonDto};
use crate::Uid;
use serde::{Deserialize, Serialize};

/// Most minutes one entry may log: a day.
pub const MAX_TIME_ENTRY_MINUTES: u32 = 24 * 60;

/// Bytes of the note of an entry.
pub const MAX_TIME_NOTE_BYTES: usize = 500;

/// Entries one issue may have. Each total reads every one of them.
pub const MAX_ISSUE_TIME_ENTRIES: usize = 1000;

/// Most minutes an issue may be expected to take: ten thousand hours.
pub const MAX_ISSUE_TIME_ESTIMATE: u32 = 10_000 * 60;

/// The query parameter that carries a [`TimeQuery`], as JSON, on a read of the time of
/// an issue and on one of its events.
pub const TIME_PARAM: &str = "time";

/// The query parameter that, whatever its value, asks for
/// [`super::MilestoneSummaryDto::time`].
pub const MILESTONE_TIME_PARAM: &str = "time_totals";

/// Who reads the time of an issue, or the events that tell who worked out how long it
/// takes, as core resolved them. Apart from the
/// [`super::Viewer`], which names nobody for a token that may not see confidential
/// issues. By default somebody who is only told the totals.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeQuery {
    /// Whose own entries, and own changes of the time estimate, they are given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<Uid>,
    /// `Developer` or above on the repo, who is given all of them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_moderator: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeEntryDto {
    /// Unique within the issue; empty only in the dry run of logging one.
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub issue: u64,
    /// Who spent it and logged it.
    #[serde(default)]
    pub person: QuestionPersonDto,
    #[serde(default)]
    pub minutes: u32,
    /// `YYYY-MM-DD`.
    #[serde(default)]
    pub day: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<String>,
    /// It couldn't be parsed: all but the id and the issue are blank. Only in the
    /// answer to deleting it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub damaged: bool,
}

impl TimeEntryDto {
    /// What the audit log keeps of deleting this entry: whose it was, by uid too, as
    /// the name may pass to another account, and nothing of what it said.
    pub fn deleted_detail(&self) -> String {
        let TimeEntryDto { id, person, .. } = self;
        if self.damaged {
            return format!("time {id}, damaged");
        }
        format!("time {id} of {} ({})", person.username, person.uid)
    }
}

/// `GET /_internal/issues/{number}/time`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueTimeDto {
    /// Minutes logged by everybody, whoever asks.
    #[serde(default)]
    pub spent: u64,
    /// As [`super::IssueSummary::time_estimate`].
    #[serde(default)]
    pub estimate: Option<u32>,
    /// Those that [`TimeQuery`] lets whoever asks read, in the order they were
    /// logged.
    #[serde(default)]
    pub entries: Vec<TimeEntryDto>,
    /// Entries that can't be parsed, which `spent` lacks.
    #[serde(default)]
    pub unreadable: usize,
    /// Their ids, if [`TimeQuery::is_moderator`]: whose they are can't be told.
    #[serde(default)]
    pub unreadable_ids: Vec<String>,
}

/// The time of the issues that are on a milestone now and that the viewer may see.
/// Nothing in it tells whoever doesn't see every issue that there are more.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneTimeDto {
    /// Minutes logged on them.
    #[serde(default)]
    pub spent: u64,
    /// The sum of their time estimates, in minutes.
    #[serde(default)]
    pub estimated: u64,
    /// How many have no time estimate: what was spent on them is in `spent` and has
    /// nothing in `estimated` to be compared with.
    #[serde(default)]
    pub without_estimate: u32,
    /// Something that can't be parsed is missing from the sums, or may be.
    #[serde(default)]
    pub partial: bool,
}

/// `POST /_internal/issues/{number}/time`: the actor's own time, always.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogTimeRequest {
    pub actor: QuestionActor,
    /// From 1 to [`MAX_TIME_ENTRY_MINUTES`].
    pub minutes: u32,
    /// `YYYY-MM-DD`, tomorrow in UTC at the latest.
    pub day: String,
    #[serde(default)]
    pub note: String,
    /// Answers what the write would leave, having checked all that it does,
    /// without storing it.
    #[serde(default)]
    pub dry_run: bool,
}

/// `POST /_internal/issues/{number}/time/{id}/edit`. What is absent stays as it is.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditTimeRequest {
    pub actor: QuestionActor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minutes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// As [`LogTimeRequest::dry_run`].
    #[serde(default)]
    pub dry_run: bool,
}

/// `POST /_internal/issues/{number}/time/{id}/delete`. The answer is the entry as
/// it was, for the audit log ([`TimeEntryDto::deleted_detail`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteTimeRequest {
    pub actor: QuestionActor,
    /// As [`LogTimeRequest::dry_run`].
    #[serde(default)]
    pub dry_run: bool,
}

/// The minutes that a duration typed by a person stands for: hours, minutes or both,
/// as `1h30m`, `1,5h`, `90m` or `1 h 30 min`. A number with no unit is refused, as it
/// could be either. Says nothing of [`MAX_TIME_ENTRY_MINUTES`] or
/// [`MAX_ISSUE_TIME_ESTIMATE`], which the caller holds it to.
pub fn parse_duration(text: &str) -> Option<u32> {
    let text = text.trim().to_ascii_lowercase();
    let (hours, rest) = match text.split_once('h') {
        Some((hours, rest)) => (Some(hours.trim_end()), rest.trim_start()),
        None => (None, text.as_str()),
    };
    let minutes = match rest {
        "" => None,
        _ => Some(rest.strip_suffix("min").or_else(|| rest.strip_suffix('m'))?.trim_end()),
    };
    if hours.is_none() && minutes.is_none() {
        return None;
    }
    let hours = hours.map_or(Some(0), minutes_of_hours)?;
    hours.checked_add(minutes.map_or(Some(0), whole_number)?)
}

/// Digits alone: `str::parse` would take a sign too.
fn whole_number(digits: &str) -> Option<u32> {
    digits
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| digits.parse().ok())
        .flatten()
}

/// `1.5` or `1,5` hours, refused unless it comes to a whole number of minutes.
fn minutes_of_hours(hours: &str) -> Option<u32> {
    let Some((whole, fraction)) = hours.split_once([',', '.']) else {
        return whole_number(hours)?.checked_mul(60);
    };
    let scale = 10u32.checked_pow(u32::try_from(fraction.len()).ok()?)?;
    let scaled = whole_number(fraction)?.checked_mul(60)?;
    if scaled % scale != 0 {
        return None;
    }
    whole_number(whole)?.checked_mul(60)?.checked_add(scaled / scale)
}
