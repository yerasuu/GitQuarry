//! The `YYYY-MM-DD` calendar date a milestone's due date is written as.
//!
//! Dates stored before validation existed may be free text (`Q3 2026`); they
//! still load and display, but sort as undated and are never overdue.

use crate::storage::milestones::{MilestoneMeta, MilestoneStatus};
use gitquarry_wire::time::{format_unix_secs, now_stamp, unix_secs};

fn is_leap_year(year: u32) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

/// `true` for exactly `YYYY-MM-DD` naming a real day, year 0001 on: the one
/// shape that also orders correctly as a string, which [`is_overdue`] and the
/// milestone ordering rely on.
pub fn is_iso_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let number = |range: std::ops::Range<usize>| -> Option<u32> {
        let digits = &text[range];
        digits
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| digits.parse().ok())?
    };
    let (Some(year), Some(month), Some(day)) = (number(0..4), number(5..7), number(8..10)) else {
        return false;
    };
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => return false,
    };
    year >= 1 && (1..=days_in_month).contains(&day)
}

/// Today in UTC as `YYYY-MM-DD`.
pub fn today() -> String {
    let mut stamp = now_stamp();
    stamp.truncate(10);
    stamp
}

/// The day after [`today`], which it already is somewhere east of UTC.
pub fn tomorrow() -> String {
    let mut stamp = format_unix_secs(unix_secs() + 24 * 60 * 60);
    stamp.truncate(10);
    stamp
}

/// An open milestone whose due date, a valid [`is_iso_date`], is before
/// `today` (also `YYYY-MM-DD`). Closed, undated and free-text ones never are.
pub fn is_overdue(milestone: &MilestoneMeta, today: &str) -> bool {
    milestone.status == MilestoneStatus::Open && is_iso_date(&milestone.due_date) && milestone.due_date.as_str() < today
}
