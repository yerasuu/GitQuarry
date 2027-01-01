//! Durations as `gq` reads and writes them. The API counts whole minutes.

use serde_json::Value;

/// The minutes in `1h30m`, `2h`, `1.5h`, `1,5h` or `90m`.
///
/// # Errors
///
/// A message for a person: anything else, a bare number included, since it
/// doesn't say whether it counts hours or minutes; and decimal hours that
/// don't come to whole minutes.
pub fn parse(raw: &str) -> Result<u32, String> {
    minutes(raw.trim())
        .ok_or_else(|| format!("`{raw}` is not a duration in whole minutes: write it as 1h30m, 1.5h or 90m"))
}

/// [`parse`], or `null` for `none`, which clears an estimate.
///
/// # Errors
///
/// As [`parse`].
pub fn parse_or_none(raw: &str) -> Result<Value, String> {
    if raw.trim().eq_ignore_ascii_case("none") {
        return Ok(Value::Null);
    }
    parse(raw).map(Value::from)
}

fn minutes(text: &str) -> Option<u32> {
    let Some((hours, rest)) = text.split_once('h') else {
        return whole(text.strip_suffix('m')?);
    };
    let after = match rest {
        "" => None,
        rest => Some(whole(rest.strip_suffix('m')?)?),
    };
    let (hours, part) = match hours.split_once(['.', ',']) {
        None => (hours, after.unwrap_or(0)),
        Some((hours, decimals)) if after.is_none() && decimals.len() <= 2 => {
            let scale = 10u32.pow(u32::try_from(decimals.len()).ok()?);
            let sixtieths = whole(decimals)? * 60;
            (hours, (sixtieths % scale == 0).then(|| sixtieths / scale)?)
        }
        Some(_) => return None,
    };
    whole(hours)?.checked_mul(60)?.checked_add(part)
}

/// Digits alone: `u32::from_str` also takes a leading `+`.
fn whole(digits: &str) -> Option<u32> {
    digits
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| digits.parse().ok())?
}

/// `minutes` the way [`parse`] reads it back: `45m`, `2h`, `1h30m`.
pub fn show(minutes: u64) -> String {
    match (minutes / 60, minutes % 60) {
        (0, minutes) => format!("{minutes}m"),
        (hours, 0) => format!("{hours}h"),
        (hours, minutes) => format!("{hours}h{minutes}m"),
    }
}
