use std::fmt;

/// Why [`super`] refused an operation, for a caller that answers each kind
/// differently (the JSON API's error codes). Every refusal the module makes
/// on purpose is an `anyhow::Error` wrapping a [`Rejection`]; anything
/// else it returns is a storage or git failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectionKind {
    /// The merge request, or the repo it is proposed from, doesn't exist.
    NotFound,
    /// The request itself can never succeed as given: an unknown branch,
    /// label or user, a source repo that isn't a fork, no title, a
    /// malformed anchor.
    Invalid,
    /// The actor may not do this to this merge request whatever its state:
    /// approving their own.
    NotAllowed,
    /// The merge request isn't in a status (or draft state) that allows it.
    WrongStatus,
    /// A review names a source head that is no longer the source head.
    StaleHead,
    /// A merge that a gate refuses for now: changes requested, required
    /// reviewers missing, a fast-forward of diverged branches, a target or
    /// source branch that is gone.
    Blocked,
    /// A concurrent write landed first; nothing of this one was applied.
    Raced,
    /// The repo is archived, so none of its merge requests changes.
    Archived,
}

/// A refusal with its [`RejectionKind`]. `Display` is the localized
/// sentence alone, which the web UI shows as is.
#[derive(Debug)]
pub struct Rejection {
    kind: RejectionKind,
    message: String,
    /// `message` without the accounts it names, if it names any.
    unnamed: Option<String>,
}

impl Rejection {
    pub fn kind(&self) -> RejectionKind {
        self.kind
    }

    /// The sentence for someone on another instance, who has no business
    /// knowing which accounts of this one a repo depends on or who has access
    /// to it: `Display`'s, less any such names.
    pub fn peer_message(&self) -> &str {
        self.unnamed.as_deref().unwrap_or(&self.message)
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
        unnamed: None,
    })
}

/// [`reject`] with a `message` that names accounts; `unnamed` is what a peer
/// gets instead ([`Rejection::peer_message`]).
pub(super) fn reject_naming(kind: RejectionKind, message: String, unnamed: String) -> anyhow::Error {
    anyhow::Error::new(Rejection {
        kind,
        message,
        unnamed: Some(unnamed),
    })
}
