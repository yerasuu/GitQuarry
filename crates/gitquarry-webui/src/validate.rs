//! Validation of form fields only this crate receives, on top of
//! `gitquarry_core::validate` (repo path, rev, sha, tree path).

use anyhow::{Result, bail};

/// A tracker comment id as `gitquarry-tracker`'s `storage::thread::thread_key`
/// mints it: 32 decimal digits of nanoseconds, `-`, 8 lowercase hex digits.
/// The id becomes a path segment of the loopback call to the tracker, so
/// anything else (a `/`, `?` or `#` first among them) is rejected before it
/// can address another repo's comment.
#[cfg(feature = "tracker")]
pub(crate) fn validate_comment_id(id: &str) -> Result<()> {
    let well_formed = id.split_once('-').is_some_and(|(nanos, suffix)| {
        nanos.len() == 32
            && nanos.bytes().all(|b| b.is_ascii_digit())
            && suffix.len() == 8
            && suffix.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    });
    if !well_formed {
        bail!("invalid comment id");
    }
    Ok(())
}

/// Longer than any label a repo would define. A filter only compares it with
/// the labels issues carry; a bulk action sends it to tracker, which checks
/// it against the repo's labels.
#[cfg(feature = "tracker")]
const MAX_LABEL_FILTER_LEN: usize = 128;

/// A label name from the issue list's filter or its bulk form.
#[cfg(feature = "tracker")]
pub(crate) fn validate_label_name(name: &str) -> Result<()> {
    if name.len() > MAX_LABEL_FILTER_LEN || name.contains(|c: char| c.is_control()) {
        bail!("invalid label name (at most {MAX_LABEL_FILTER_LEN} bytes, no control characters)");
    }
    Ok(())
}

const MAX_NAMESPACE_LEN: usize = 255;

/// The decoded `<namespace>` segment of a `/_packages/<namespace>/...` URL:
/// a username, or a group name whose nesting `/` arrived as `%2F`. It is
/// looked up as a user and then as a group, both S3 key segments, so empty,
/// `.` and `..` segments, backslashes and control characters are refused.
pub(crate) fn validate_package_namespace(namespace: &str) -> Result<()> {
    if namespace.is_empty() || namespace.len() > MAX_NAMESPACE_LEN {
        bail!("empty or too-long namespace (max {MAX_NAMESPACE_LEN} bytes)");
    }
    if namespace.contains(|c: char| c.is_control() || c == '\\') {
        bail!("invalid namespace (control characters or '\\\\')");
    }
    if namespace.split('/').any(|seg| matches!(seg, "" | "." | "..")) {
        bail!("invalid namespace (empty, '.' or '..' segment)");
    }
    Ok(())
}
