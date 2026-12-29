//! The refusals known to come before anything was written, told apart from the
//! failures that may have come after: a write whose answer was lost looks like
//! one that never happened.

/// A refusal decided before the first write. Whoever returns one vouches for
/// that, so an error of a read or a write never becomes one.
#[derive(Debug)]
pub struct Unwritten(String);

impl Unwritten {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    /// `refusal` marked as one, for a check whose own error is only a message.
    pub fn from_check(refusal: anyhow::Error) -> anyhow::Error {
        Self(refusal.to_string()).into()
    }
}

impl std::fmt::Display for Unwritten {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unwritten {}
