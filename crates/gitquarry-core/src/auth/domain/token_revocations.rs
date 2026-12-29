//! What the audit trail says of the federation tokens that creating or deleting
//! an account revokes, and of a creation that failed once the account was or
//! may have been stored, the same whoever asked: the API, `/_users` or a
//! command.

use super::user::{CreationUnconfirmed, FederationTokensRevoked, StoredUnsettled};
use crate::auth::federation_token::RevocationUnconfirmed;
use gitquarry_wire::Uid;

/// An entry of the audit trail, still without who asked for it.
#[derive(Debug)]
pub struct Entry {
    pub action: &'static str,
    pub target: String,
    pub detail: String,
}

/// The entries that [`super::user::create`] or [`super::user::delete`] of
/// `owner` leaves its caller to record, whatever it returned: `revoked` is what
/// a creation added to its own, and `failure` its error, which may name more
/// tokens or say that a revocation was never confirmed. That last entry names
/// the token or, if federation didn't tell which they were, the account. A
/// creation that succeeded is the caller's own entry to write.
pub fn to_audit(owner: &str, revoked: &[Uid], failure: Option<&anyhow::Error>) -> Vec<Entry> {
    let by_failure = failure
        .and_then(|e| e.downcast_ref())
        .map_or(&[][..], |FederationTokensRevoked(tokens)| tokens);
    let mut entries: Vec<_> = revoked
        .iter()
        .chain(by_failure)
        .map(|uid| Entry {
            action: "federation_token.revoke",
            target: uid.to_string(),
            detail: format!("owner={owner}"),
        })
        .collect();
    if let Some(unconfirmed) = failure.and_then(|e| e.downcast_ref()) {
        let (target, silent) = match unconfirmed {
            RevocationUnconfirmed::ByFederation => (owner.to_string(), "federation"),
            RevocationUnconfirmed::ByBucket(uid) => (uid.to_string(), "the bucket"),
        };
        entries.push(Entry {
            action: "federation_token.unconfirmed",
            target,
            detail: format!("action=revoke, owner={owner}, no answer from {silent}"),
        });
    }
    if let Some(unsettled) = failure.and_then(|e| e.downcast_ref::<StoredUnsettled>()) {
        entries.push(Entry {
            action: "user.add_user",
            target: owner.to_string(),
            detail: unsettled.to_string(),
        });
    } else if failure.is_some_and(|e| e.is::<CreationUnconfirmed>()) {
        entries.push(Entry {
            action: "user.unconfirmed",
            target: owner.to_string(),
            detail: "action=add_user, no answer from the bucket".to_string(),
        });
    }
    entries
}
