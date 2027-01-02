//! What tells people of what happened on an issue: tracker knows who it concerns
//! and core who they are and what they may read, so tracker proposes and core
//! decides. Nothing here carries any of the issue's text.

use super::issues::MAX_ISSUE_ASSIGNEES;
use crate::Uid;
use crate::mentions::MAX_USER_MENTIONS_PER_TEXT;
use serde::{Deserialize, Serialize};

/// Accounts subscribed to one issue, besides its author and its assignees, who
/// always are.
pub const MAX_ISSUE_SUBSCRIBERS: usize = 200;

/// What tracker sends at most in one [`NoticesRequest`]: whoever was assigned,
/// the mentioned, the author, the assignees and the subscribers, one that is
/// several of them as many times.
pub const MAX_NOTICE_RECIPIENTS: usize =
    2 * MAX_ISSUE_ASSIGNEES + 1 + MAX_USER_MENTIONS_PER_TEXT + MAX_ISSUE_SUBSCRIBERS;

/// Why somebody is told of an issue, the weakest reason first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeReason {
    /// Somebody commented on an issue they follow.
    Commented,
    Mentioned,
    Assigned,
}

/// Somebody an issue may concern. A name alone is not them: it can be taken again
/// once its account is deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeRecipient {
    pub username: String,
    /// The account it has to be, if it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<Uid>,
    /// Without [`Self::uid`], when the name was signed with: it is for the account
    /// only if it provably had the name then. With neither, it is for whoever has
    /// the name now, as in a text just written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_at: Option<String>,
    pub reason: NoticeReason,
}

/// `POST /_internal/tracker/notices` (tracker → core), once a write that concerns
/// somebody is stored. Apart from [`super::TrackerEvent`], which feeds the
/// webhooks: this one is sent for confidential issues too.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoticesRequest {
    pub repo_uid: Uid,
    pub number: u64,
    /// Without a default, like [`Self::readers`]: leaving them out must not read
    /// as a public issue.
    pub confidential: bool,
    /// Who sees a confidential issue without seeing every one of the repo.
    pub readers: Vec<Uid>,
    /// Who did it, and so isn't told.
    pub actor: String,
    /// At most [`MAX_NOTICE_RECIPIENTS`].
    pub recipients: Vec<NoticeRecipient>,
}

/// An account that was told.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifiedAccount {
    pub username: String,
    pub uid: Uid,
}

/// Only for tracker to subscribe those it names. Who was left out, and why, must
/// not reach whoever wrote the text: it would tell them who has an account and
/// what they may read.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NoticesResponse {
    pub notified: Vec<NotifiedAccount>,
}
