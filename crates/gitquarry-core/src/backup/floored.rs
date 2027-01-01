//! The records that a release below some reader floor would spoil or give away,
//! for the copies that write them without the code that raised it: the first one
//! of the live bucket may be stored after the copy has taken its floor.

use crate::auth::access;
use crate::crypto::Cipher;
use crate::migrations::{CONFIDENTIAL_READER_FLOOR, QUESTION_READER_FLOOR, TIME_READER_FLOOR, TOKEN_READER_FLOOR};
use crate::storage::REPOS_PREFIX;
use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Clone, Copy)]
pub(super) enum Floored {
    Token,
    Issue,
    Question,
    Time,
}

/// The part of `gitquarry-tracker`'s issues that an earlier release would give away
/// or drop.
#[derive(Deserialize)]
struct Issue {
    #[serde(default)]
    confidential: bool,
    #[serde(default)]
    time_estimate: Option<u32>,
}

impl Floored {
    /// What is stored at `key`, `None` if no record there needs a floor.
    pub(super) fn at(key: &str) -> Option<Self> {
        if access::is_token_key(key) {
            Some(Floored::Token)
        } else if is_issue_key(key) {
            Some(Floored::Issue)
        } else if tail_in_repo(key).is_some_and(|tail| tail.starts_with("issue-questions/")) {
            Some(Floored::Question)
        } else if is_time_key(key) {
            Some(Floored::Time)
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
                issue_needs(&plain)
            }
            Floored::Question => {
                cipher.open(key, sealed).context("decrypting the question")?;
                Some(QUESTION_READER_FLOOR)
            }
            Floored::Time => {
                cipher.open(key, sealed).context("decrypting the time entry")?;
                Some(TIME_READER_FLOOR)
            }
        })
    }
}

/// As [`Floored::needs`], for the decrypted issue `plain`.
pub(super) fn issue_needs(plain: &[u8]) -> Option<u32> {
    let issue = rmp_serde::from_slice::<Issue>(plain).ok()?;
    let marked = issue.confidential.then_some(CONFIDENTIAL_READER_FLOOR);
    marked.max(issue.time_estimate.map(|_minutes| TIME_READER_FLOOR))
}

/// Not so for the comments and events of an issue, which are kept below it.
fn is_issue_key(key: &str) -> bool {
    tail_in_repo(key)
        .and_then(|tail| tail.strip_prefix("issues/"))
        .and_then(|name| name.strip_suffix(".json"))
        .is_some_and(|number| number.bytes().all(|b| b.is_ascii_digit()))
}

/// Not so for what s3db keeps of a deleted entry, which no total counts.
fn is_time_key(key: &str) -> bool {
    tail_in_repo(key)
        .and_then(|tail| tail.strip_prefix("issue-time/"))
        .is_some_and(|name| !name.starts_with('.'))
}

/// What follows `repos/<uid>/`.
fn tail_in_repo(key: &str) -> Option<&str> {
    let rest = key.strip_prefix(REPOS_PREFIX)?.strip_prefix('/')?;
    rest.split_once('/').map(|(_uid, tail)| tail)
}
