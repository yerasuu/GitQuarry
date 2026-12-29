//! A stored timestamp as the issue page shows it: how long ago it was, with
//! the exact stamp in the tooltip. Rendered on the server, so it needs no
//! script and is as of the page load.

use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::issues as t;
use maud::{Html, html};

/// The stamp itself where it isn't one this can read.
pub(super) fn time(stamp: &str, locale: Locale) -> Html {
    match unix_secs(stamp) {
        Some(then) => {
            let ago = ago(gitquarry_wire::time::unix_secs().saturating_sub(then), locale);
            html! { time datetime=(stamp) title=(stamp) { (ago) } }
        }
        None => html! { span { (stamp) } },
    }
}

/// A time in the future, from a clock ahead of this one, reads as just now.
fn ago(secs: u64, locale: Locale) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    const MONTH: u64 = 30 * DAY;
    const YEAR: u64 = 365 * DAY;
    match secs {
        0..MINUTE => t::time_just_now(locale),
        MINUTE..HOUR => t::time_minutes_ago(locale, secs / MINUTE),
        HOUR..DAY => t::time_hours_ago(locale, secs / HOUR),
        DAY..MONTH => t::time_days_ago(locale, secs / DAY),
        MONTH..YEAR => t::time_months_ago(locale, secs / MONTH),
        _ => t::time_years_ago(locale, secs / YEAR),
    }
}

/// Reads `YYYY-MM-DDTHH:MM:SS`, whatever separates the numbers, as UTC. The
/// inverse of `gitquarry_wire::time::format_unix_secs`.
fn unix_secs(stamp: &str) -> Option<u64> {
    let mut parts = stamp
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<u32>().ok());
    let mut next = || parts.next().flatten();
    let (year, month, day) = (next()?, next()?, next()?);
    let (hour, minute, second) = (next()?, next()?, next()?);
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // Days since the epoch counted from March, so a leap day ends its year.
    let year = u64::from(if month <= 2 { year - 1 } else { year });
    let month = u64::from((month + 9) % 12);
    let day_of_year = (153 * month + 2) / 5 + u64::from(day) - 1;
    let days = year * 365 + year / 4 - year / 100 + year / 400 + day_of_year - 719_468;
    Some(days * 86_400 + u64::from(hour * 3600 + minute * 60 + second))
}
