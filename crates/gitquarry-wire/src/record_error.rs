//! Showing why a stored record can't be read, without showing the record.

use std::fmt::Write;

/// `error` and its causes, as `{error:#}` shows them, except that the decode
/// error of a stored record is replaced by a fixed sentence: it quotes the
/// value that didn't fit, which may be a key, a token or a password hash. The
/// causes above it still name the record.
///
/// For any error that may come from reading a record, wherever it goes: a
/// log, a command's output or a page.
pub fn without_contents(error: &anyhow::Error) -> String {
    let mut shown = String::new();
    for cause in error.chain() {
        if !shown.is_empty() {
            shown.push_str(": ");
        }
        if cause.is::<rmp_serde::decode::Error>() {
            shown.push_str("what it holds isn't a valid record");
            break;
        }
        // Writing to a `String` never fails.
        let _ = write!(shown, "{cause}");
    }
    shown
}
