use std::fmt;

/// Why [`super`] refused an operation, for a caller that answers each kind
/// differently (the JSON API's error codes). Every refusal the module makes
/// on purpose is an `anyhow::Error` wrapping a [`Rejection`]; anything
/// else it returns is a storage or git failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectionKind {
    /// No release for the tag, or no asset by that name on it.
    NotFound,
    /// The request can never succeed as given: a tag the repo doesn't
    /// have, a target that names no commit, a tag that already points at
    /// another commit than the target.
    Invalid,
    /// The tag already has a release, or the release already has an asset
    /// by that name.
    AlreadyExists,
    /// An asset over [`super::MAX_ASSET_BYTES`].
    TooLarge,
    /// An asset that would take the repo's owner past their storage quota.
    OverQuota,
    /// A protected tag, which whoever asked may not create.
    Protected,
    /// The repo is archived, so none of its releases or refs changes.
    Archived,
}

/// A refusal with its [`RejectionKind`]. `Display` is the localized
/// sentence alone, which the web UI shows as is.
#[derive(Debug)]
pub struct Rejection {
    kind: RejectionKind,
    message: String,
}

impl Rejection {
    pub fn kind(&self) -> RejectionKind {
        self.kind
    }

    /// The [`Rejection`] `err` carries, if it is one.
    pub fn of(err: &anyhow::Error) -> Option<&Rejection> {
        err.downcast_ref()
    }
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Rejection {}

pub(super) fn reject(kind: RejectionKind, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(Rejection {
        kind,
        message: message.into(),
    })
}
