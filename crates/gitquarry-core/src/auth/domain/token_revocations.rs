//! What the audit trail says of the federation tokens that creating or deleting
//! an account revokes, the same whoever asked: the API, `/_users` or a command.

use super::user::FederationTokensRevoked;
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
/// tokens or say that federation never told which it revoked. That last entry
/// names the account, the only thing known of those tokens.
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
    if failure.is_some_and(|e| e.is::<RevocationUnconfirmed>()) {
        entries.push(Entry {
            action: "federation_token.unconfirmed",
            target: owner.to_string(),
            detail: format!("action=revoke, owner={owner}, no answer from federation"),
        });
    }
    entries
}
