//! The records that a release below some reader floor would spoil or give away,
//! for the copies that write them without the code that raised it: the first one
//! of the live bucket may be stored after the copy has taken its floor.

use crate::auth::access;
use crate::crypto::Cipher;
use crate::migrations::{CONFIDENTIAL_READER_FLOOR, TOKEN_READER_FLOOR};
use crate::storage::REPOS_PREFIX;
use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Clone, Copy)]
pub(super) enum Floored {
    Token,
    Issue,
}

/// The part of `gitquarry-tracker`'s issues that says who may see them.
#[derive(Deserialize)]
struct Issue {
    #[serde(default)]
    confidential: bool,
}

impl Floored {
    /// What is stored at `key`, `None` if no record there needs a floor.
    pub(super) fn at(key: &str) -> Option<Self> {
        if access::is_token_key(key) {
            Some(Floored::Token)
        } else if is_issue_key(key) {
            Some(Floored::Issue)
        } else {
            None
        }
    }

    /// The floor that this record, still `sealed` at `key`, needs. `None` for one
    /// that every release copes with, and for one that this release can't decode.
    ///
    /// # Errors
    ///
    /// It doesn't open under `key`.
    pub(super) fn needs(self, cipher: &Cipher, key: &str, sealed: &[u8]) -> Result<Option<u32>> {
        Ok(match self {
            Floored::Token => access::is_sealed_in_new_form(cipher, key, sealed)?.then_some(TOKEN_READER_FLOOR),
            Floored::Issue => {
                let plain = cipher.open(key, sealed).context("decrypting the issue")?;
                rmp_serde::from_slice::<Issue>(&plain)
                    .is_ok_and(|issue| issue.confidential)
                    .then_some(CONFIDENTIAL_READER_FLOOR)
            }
        })
    }
}

/// Not so for the comments and events of an issue, which are kept below it.
fn is_issue_key(key: &str) -> bool {
    key.strip_prefix(REPOS_PREFIX)
        .and_then(|rest| rest.strip_prefix('/'))
        .and_then(|rest| rest.split_once('/'))
        .and_then(|(_uid, tail)| tail.strip_prefix("issues/"))
        .and_then(|name| name.strip_suffix(".json"))
        .is_some_and(|number| number.bytes().all(|b| b.is_ascii_digit()))
}
