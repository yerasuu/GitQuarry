//! The calendar formula every crate stamps its bucket timestamps with.
//! Lives here, below core, tracker, federation and artifacts, so none of them
//! needs a date dependency or its own copy of a few lines of pure math.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Howard Hinnant's
/// [`civil_from_days`](https://howardhinnant.github.io/date_algorithms.html#civil_from_days):
/// days since 1970-01-01 to proleptic-Gregorian `(year, month, day)`, exact
/// for negative days too.
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `secs` since the Unix epoch as `YYYY-MM-DDTHH:MM:SSZ`. Fixed width, so
/// stamps compare lexicographically in chronological order.
pub fn format_unix_secs(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Whole seconds since the Unix epoch; `0` if the system clock is set before
/// it.
pub fn unix_secs() -> u64 {
    since_epoch().as_secs()
}

/// [`unix_secs`] in milliseconds, saturating at `u64::MAX`.
pub fn unix_millis() -> u64 {
    u64::try_from(since_epoch().as_millis()).unwrap_or(u64::MAX)
}

/// [`unix_secs`] in nanoseconds.
pub fn unix_nanos() -> u128 {
    since_epoch().as_nanos()
}

fn since_epoch() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}

/// [`format_unix_secs`] of the current time.
pub fn now_stamp() -> String {
    format_unix_secs(unix_secs())
}
