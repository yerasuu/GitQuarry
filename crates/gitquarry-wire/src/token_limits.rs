//! The limits core's API tokens and federation's tokens share, so that one
//! can't change on a side only.

/// The most repos one token may name. In core it binds what is added to an
/// API token, not the tokens made in its web UI.
pub const MAX_REPOS_PER_TOKEN: usize = 256;

/// Days a new or renewed token lives when nothing asks for more or less,
/// unless the operator maximum is lower.
pub const DEFAULT_LIFETIME_DAYS: u32 = 90;

/// The longest label of a token, in bytes.
pub const MAX_TOKEN_LABEL_LEN: usize = 128;
