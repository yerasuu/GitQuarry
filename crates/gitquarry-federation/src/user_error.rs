//! What a failure may tell the person who caused it. Most errors in this
//! crate name something only the operator may see (a bucket key or path,
//! core's loopback address, a peer's answer), so nothing is shown unless it
//! was marked as written for the user.

use std::fmt;

/// A sentence safe to show to any user. Return it as the error itself, or
/// attach it with `anyhow`'s `context` to a storage or network failure that
/// needs explaining without being quoted.
#[derive(Debug)]
pub struct UserError(String);

impl UserError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    /// `error`'s outermost sentence marked as showable, for a check that only
    /// ever quotes what the user sent. What caused it stays behind it, for the
    /// log alone.
    pub fn from_check(error: anyhow::Error) -> anyhow::Error {
        let shown = Self(error.to_string());
        if error.chain().len() > 1 {
            error.context(shown)
        } else {
            shown.into()
        }
    }
}

impl fmt::Display for UserError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UserError {}

/// The [`UserError`] in `error`, or "`what` failed" when it carries none.
/// Whatever is left out goes to the log.
pub(crate) fn explain(what: &str, error: &anyhow::Error) -> String {
    let shown = error.downcast_ref::<UserError>();
    if shown.is_none() || error.chain().len() > 1 {
        tracing::warn!(target: "gitquarry_federation::user_error", what, error = %format!("{error:#}"), "request failed");
    }
    shown.map_or_else(|| format!("{what} failed, try again later"), UserError::to_string)
}
