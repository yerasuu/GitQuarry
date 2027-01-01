//! Whose something signed with a username is. Shared policy and not a DTO: core
//! and tracker both let an author do what others can't, and a name alone doesn't
//! say who that is, as it can be taken again once its account is deleted.

use crate::{MergeRequestMeta, MrComment, Uid};

/// The account asking for what only an author may do.
#[derive(Debug, Clone, Copy)]
pub struct Account<'a> {
    pub username: &'a str,
    pub uid: &'a Uid,
    /// `None` if nothing tells when it was created.
    pub created_at: Option<&'a str>,
    /// Since when an operator answers for the name having been theirs, for an
    /// account without `created_at`. They may have had it for longer, so unlike
    /// that date it never proves that something older is somebody else's.
    pub vouched_since: Option<&'a str>,
}

/// What a record says of who it is by.
#[derive(Debug, Clone, Copy)]
pub struct Signature<'a> {
    pub username: &'a str,
    /// `None` for a record from before it was stored, or that a release without
    /// it has written since.
    pub uid: Option<&'a Uid>,
    /// When the name was known to be that of whoever it means.
    pub at: &'a str,
}

/// Whether a [`Signature`] is of an [`Account`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Whose {
    Theirs,
    /// The name is theirs, but it may have been somebody else's then. Grants
    /// nothing; a check that the author must not pass takes it for
    /// [`Self::Theirs`].
    Unproven,
    Others,
}

impl Signature<'_> {
    pub fn whose(&self, account: &Account<'_>) -> Whose {
        if let Some(uid) = self.uid {
            return if !uid.is_empty() && uid == account.uid {
                Whose::Theirs
            } else {
                Whose::Others
            };
        }
        if self.username != account.username {
            return Whose::Others;
        }
        match account.created_at {
            // Stamps are in whole seconds, so in the same one a name may have
            // passed from one account to another.
            Some(created_at) if !account.uid.is_empty() && created_at < self.at => Whose::Theirs,
            Some(created_at) if !self.at.is_empty() && created_at > self.at => Whose::Others,
            None if !account.uid.is_empty() && account.vouched_since.is_some_and(|since| since < self.at) => {
                Whose::Theirs
            }
            Some(_) | None => Whose::Unproven,
        }
    }

    /// Whether `account` may do what only the author may.
    pub fn is_of(&self, account: &Account<'_>) -> bool {
        self.whose(account) == Whose::Theirs
    }
}

impl MergeRequestMeta {
    pub fn signature(&self) -> Signature<'_> {
        Signature {
            username: &self.author,
            uid: self.author_uid.as_ref(),
            at: &self.created_at,
        }
    }
}

impl MrComment {
    pub fn signature(&self) -> Signature<'_> {
        Signature {
            username: &self.author,
            uid: self.author_uid.as_ref(),
            at: &self.created_at,
        }
    }
}
