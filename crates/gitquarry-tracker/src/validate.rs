//! Checks on what reaches tracker over its loopback API, applied before
//! anything is read or written.

use anyhow::{Result, bail};
use gitquarry_wire::Uid;

/// Accepts only the shape [`Uid::new`] produces: 32 lowercase hex digits.
/// The uid becomes the prefix of every issue, board and milestone key, and
/// `s3db::Collection::new_owned` takes that prefix as given, so a `/` or a
/// `..` here would address another repo's collections.
pub(crate) fn validate_uid(raw: &str) -> Result<Uid> {
    if raw.len() != 32 || !raw.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        bail!("invalid uid (expected 32 lowercase hex digits)");
    }
    Ok(Uid::from(raw.to_string()))
}

/// One issues-by-number call is one page's worth of cards (a board holds at
/// most 200); past that it would be a scan by another name.
const MAX_ISSUE_NUMBERS: usize = 200;

/// A comma-separated list of issue numbers, duplicates dropped in place.
pub(crate) fn validate_issue_numbers(raw: &str) -> Result<Vec<u64>> {
    let mut numbers = Vec::new();
    for part in raw.split(',').filter(|part| !part.is_empty()) {
        let Ok(number) = part.parse::<u64>() else {
            bail!("invalid issue number {part:?}");
        };
        if !numbers.contains(&number) {
            numbers.push(number);
        }
        if numbers.len() > MAX_ISSUE_NUMBERS {
            bail!("too many issue numbers (max {MAX_ISSUE_NUMBERS})");
        }
    }
    Ok(numbers)
}
