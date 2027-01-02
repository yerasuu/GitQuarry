//! Who an answer of tracker's is for. Core decides it for every request it
//! forwards and tracker leaves out what they may not see, so no page or
//! endpoint filters on its own.

use crate::Uid;
use crate::authorship::Account;
use serde::{Deserialize, Serialize};

/// The query parameter that carries a [`Viewer`], as JSON, on every loopback
/// call about a repo's issues.
pub const VIEWER_PARAM: &str = "viewer";

/// What the one asking may see of a repo beyond what is public in it. That
/// they may read the repo at all is checked by core before it asks.
///
/// Every way of leaving something out narrows it: a field missing on the wire
/// grants nothing, and neither does a grant that names no account. A request
/// without a viewer is [`Self::public`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Viewer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    uid: Option<Uid>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    sees_confidential: bool,
}

impl Viewer {
    /// Someone who sees only what anybody who can read the repo does.
    pub fn public() -> Self {
        Viewer {
            uid: None,
            sees_confidential: false,
        }
    }

    /// The account `uid`: by uid because a username can pass to somebody else.
    /// `sees_confidential` must hold only for `Developer` or above on the repo,
    /// and for a token only if it was granted that itself. An account without a
    /// uid is [`Self::public`], as nothing could tell it from another one.
    pub fn account(uid: Uid, sees_confidential: bool) -> Self {
        if uid.is_empty() {
            return Self::public();
        }
        Viewer {
            uid: Some(uid),
            sees_confidential,
        }
    }

    pub fn uid(&self) -> Option<&Uid> {
        self.uid.as_ref()
    }

    /// Whether they see every confidential issue of the repo, not only those
    /// they take part in.
    pub fn sees_confidential(&self) -> bool {
        self.uid.is_some() && self.sees_confidential
    }

    /// Whether they may be told of an issue at all, that it exists included:
    /// `readers` are who sees it, while `confidential`, without seeing every one.
    /// The one rule of who sees an issue, for tracker and core alike.
    pub fn sees_issue(&self, confidential: bool, readers: &[Uid]) -> bool {
        !confidential || self.sees_confidential() || self.uid().is_some_and(|uid| readers.contains(uid))
    }
}

/// The account a username names now, as core answers it to the tracker for
/// whom a confidential issue is shown to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NamedAccount {
    pub uid: Uid,
    /// `None` if the account is from before its date was recorded, so nothing
    /// tells whether somebody else had the name earlier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// As [`Account::vouched_since`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vouched_since: Option<String>,
}

impl NamedAccount {
    /// The account for [`Signature::whose`](crate::authorship::Signature::whose),
    /// `username` being the name it was asked for by.
    pub fn called<'a>(&'a self, username: &'a str) -> Account<'a> {
        Account {
            username,
            uid: &self.uid,
            created_at: self.created_at.as_deref(),
            vouched_since: self.vouched_since.as_deref(),
        }
    }
}
