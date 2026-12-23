//! Telling one create attempt's index claims from another's.

use crate::storage::uid::Uid;
use s3db::txn::TxnOp;
use serde_json::Value;

/// Gives every claim in `claims` a value no other attempt writes.
///
/// On a backend without native transactions, `s3db::txn::run` undoes a lost
/// attempt by deleting every key that holds the value it meant to write, so
/// two attempts writing the same bytes undo each other: adding a user that
/// already exists would free that user's namespace, email and key. The
/// extra field is ignored by every reader of these entries, and entries
/// stored without it stay valid.
pub(super) fn mark_attempt(claims: &mut [TxnOp]) {
    let attempt = Uid::new();
    for claim in claims {
        if let Value::Object(fields) = &mut claim.value {
            fields.insert("attempt".to_string(), attempt.as_str().into());
        }
    }
}
