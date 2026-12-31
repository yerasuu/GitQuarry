//! Checks on what reaches tracker over its loopback API, applied before
//! anything is read or written.

use anyhow::{Result, bail};
use gitquarry_wire::Uid;
use gitquarry_wire::tracker::Viewer;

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

/// A [`Viewer`] as core sends it, its account in the shape [`validate_uid`]
/// accepts. The JSON itself is not quoted back.
pub(crate) fn validate_viewer(raw: &str) -> Result<Viewer> {
    let Ok(viewer) = serde_json::from_str::<Viewer>(raw) else {
        bail!("invalid viewer");
    };
    if let Some(uid) = viewer.uid() {
        validate_uid(uid.as_str())?;
    }
    Ok(viewer)
}

/// One issues-by-number call is one page's worth of cards (a board holds at
/// most 200); past that it would be a scan by another name.
const MAX_ISSUE_NUMBERS: usize = 200;

/// A comma-separated list of issue numbers, duplicates dropped in place.
pub(crate) fn validate_issue_numbers(raw: &str) -> Result<Vec<u64>> {
    let mut numbers = Vec::new();
    for part in raw.split(',').filter(|part| !part.is_empty()) {
        let Ok(number) = part.parse::<u64>() else {
            bail!("invalid task number {part:?}");
        };
        if !numbers.contains(&number) {
            numbers.push(number);
        }
        if numbers.len() > MAX_ISSUE_NUMBERS {
            bail!("too many task numbers (max {MAX_ISSUE_NUMBERS})");
        }
    }
    Ok(numbers)
}

/// Longer than any etag or fingerprint tracker hands out; a version past it
/// can't match anything stored.
const MAX_VERSION_LEN: usize = 128;

/// An `expected_version` as a client sends it back. It is only ever
/// compared with the stored version, never used as a key; the bound keeps a
/// malformed one a clear 400 instead of a conflict nobody can resolve.
pub(crate) fn validate_version(raw: Option<&str>) -> Result<Option<&str>> {
    let Some(version) = raw else {
        return Ok(None);
    };
    if version.is_empty() || version.len() > MAX_VERSION_LEN || version.contains(char::is_control) {
        bail!("invalid expected_version (1 to {MAX_VERSION_LEN} bytes, no control characters)");
    }
    Ok(Some(version))
}

/// Same bound as core's `MAX_USERNAME_LEN`.
const MAX_ACTOR_LEN: usize = 128;

/// The acting user core resolved from its session before calling here, held
/// to core's own username rules (`auth::access::validate_username`). It is
/// stored verbatim on the issue and its event thread, so a malformed one is
/// refused rather than recorded as somebody.
pub(crate) fn validate_actor(raw: &str) -> Result<&str> {
    if raw.trim().is_empty() || raw.len() > MAX_ACTOR_LEN {
        bail!("empty or too-long actor (max {MAX_ACTOR_LEN} bytes)");
    }
    if raw.contains(|c: char| c.is_control() || c == '/' || c == '\\') {
        bail!("invalid actor (control characters, '/' or '\\')");
    }
    Ok(raw)
}
