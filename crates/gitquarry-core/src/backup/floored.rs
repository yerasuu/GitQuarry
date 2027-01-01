//! The records that a release below some reader floor would spoil or give away,
//! for the copies that write them without the code that raised it: the first one
//! of the live bucket may be stored after the copy has taken its floor.

use crate::auth::access;
use crate::backup::never_back::Sealed;
use crate::crypto::Cipher;
use crate::migrations::{CONFIDENTIAL_READER_FLOOR, QUESTION_READER_FLOOR, TOKEN_READER_FLOOR};
use crate::storage::{REPOS_PREFIX, put_json};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy)]
pub(super) enum Floored {
    Token,
    Issue,
    Question,
}

/// The part of `gitquarry-tracker`'s issues that says who may see them.
#[derive(Deserialize)]
struct Issue {
    #[serde(default)]
    confidential: bool,
}

/// Only its name is ever read.
#[derive(Serialize)]
struct Announcement {}

impl Floored {
    /// What is stored at `key`, `None` if no record there needs a floor.
    pub(super) fn at(key: &str) -> Option<Self> {
        if access::is_token_key(key) {
            Some(Floored::Token)
        } else if is_issue_key(key) {
            Some(Floored::Issue)
        } else if tail_in_repo(key).is_some_and(|tail| tail.starts_with("issue-questions/")) {
            Some(Floored::Question)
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
            Floored::Question => {
                cipher.open(key, sealed).context("decrypting the question")?;
                Some(QUESTION_READER_FLOOR)
            }
        })
    }
}

/// To be called before the issue in `sealed` is restored to `live_key`; does nothing
/// for any other record, nor for an issue that isn't confidential.
///
/// A running tracker may keep the public version that the restored one replaces. It
/// reads again the issues that `gitquarry-tracker`'s `storage::issue_marks` names,
/// which is where its own writes announce one.
///
/// # Errors
///
/// `sealed` doesn't open under `key`, or the bucket failed. The issue must not be
/// written then.
pub(super) async fn announce_confidential(
    cipher: &Cipher,
    key: &str,
    sealed: &[u8],
    live: Sealed<'_>,
    live_key: &str,
) -> Result<()> {
    if !is_issue_key(live_key) || Floored::Issue.needs(cipher, key, sealed)?.is_none() {
        return Ok(());
    }
    let Some((repo, name)) = live_key.split_once("/issues/") else {
        return Ok(());
    };
    let mark = format!("{repo}/issue-index/marked/{name}");
    // A conflict means that it was announced before.
    let _ = put_json(live.backend, &mark, &Announcement {}, None, live.cipher)
        .await
        .context("announcing a confidential issue")?;
    Ok(())
}

/// Not so for the comments and events of an issue, which are kept below it.
fn is_issue_key(key: &str) -> bool {
    tail_in_repo(key)
        .and_then(|tail| tail.strip_prefix("issues/"))
        .and_then(|name| name.strip_suffix(".json"))
        .is_some_and(|number| number.bytes().all(|b| b.is_ascii_digit()))
}

/// What follows `repos/<uid>/`.
fn tail_in_repo(key: &str) -> Option<&str> {
    let rest = key.strip_prefix(REPOS_PREFIX)?.strip_prefix('/')?;
    rest.split_once('/').map(|(_uid, tail)| tail)
}
