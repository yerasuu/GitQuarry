//! Whether somebody is who an issue or a comment names. Every right of an author
//! or an assignee is decided here, never by comparing usernames.

use crate::state::TrackerState;
use anyhow::Result;
use gitquarry_wire::Uid;
use gitquarry_wire::authorship::{Account, Signature, Whose};

/// Who asks for something, as the caller resolved them.
#[derive(Debug, Clone, Copy)]
pub struct Requester<'a> {
    pub username: &'a str,
    /// Without one they are nobody's author.
    pub uid: Option<&'a Uid>,
    /// `Developer` or above on the repo.
    pub is_moderator: bool,
}

/// Whether the account `uid`, called `username`, is the one `signature` means.
/// Core is only asked about it for a record with no uid.
///
/// # Errors
///
/// A failed call to core.
pub(super) async fn is_of(
    state: &TrackerState,
    signature: Signature<'_>,
    username: &str,
    uid: Option<&Uid>,
) -> Result<bool> {
    let Some(uid) = uid else {
        return Ok(false);
    };
    let undated = Account {
        username,
        uid,
        created_at: None,
    };
    match signature.whose(&undated) {
        Whose::Theirs => Ok(true),
        Whose::Others => Ok(false),
        Whose::Unproven => {
            let account = state.core.account(username).await?;
            Ok(account.is_some_and(|account| {
                account.uid == *uid
                    && signature.is_of(&Account {
                        created_at: account.created_at.as_deref(),
                        ..undated
                    })
            }))
        }
    }
}
