//! Validation of form fields only this crate receives, on top of
//! `gitquarry_core::validate` (repo path, rev, sha, tree path).

#[cfg(feature = "tracker")]
use anyhow::bail;
use anyhow::{Result, ensure};
use gitquarry_i18n::Locale;
use gitquarry_i18n::web::repo::merges as t;

/// Refuses a comment form's text that has nothing left once
/// [`gitquarry_core::validate::trim_blank_lines`] has been over it. A review is
/// not a comment: its verdict is enough.
pub(crate) fn require_comment(text: &str, locale: Locale) -> Result<()> {
    ensure!(!text.is_empty(), "{}", gitquarry_i18n::shared::empty_comment(locale));
    Ok(())
}

/// [`gitquarry_core::validate::validate_rev`] for both branches of a new merge
/// request, saying which of them is wrong.
pub(crate) fn require_merge_branches(source: &str, target: &str, locale: Locale) -> Result<()> {
    for (label, branch) in [
        (t::source_branch_label(locale), source),
        (t::target_branch_label(locale), target),
    ] {
        ensure!(!branch.is_empty(), "{}", t::branch_missing(locale, &label));
        ensure!(
            gitquarry_core::validate::validate_rev(branch).is_ok(),
            "{}",
            t::branch_invalid(locale, &label)
        );
    }
    Ok(())
}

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
