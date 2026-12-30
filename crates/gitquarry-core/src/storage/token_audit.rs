//! Each API token's own copy of the audit events its requests caused, under
//! `.conf/index/pat-audit/<token_uid>/`, so `GET /_api/v1/tokens/self/audit`
//! reads one token's prefix instead of filtering the instance-wide trail in
//! [`super::audit`], which is keyed by time alone and names no token.
//!
//! Entry names are the inverted millisecond timestamp plus a random suffix,
//! so the ascending order a LIST returns is newest first and a page resumes
//! from a name. Create-only like the trail it shadows; once the token is
//! gone they are only kept archived ([`clear`]), since nothing else reads them.

use super::INDEX_PREFIX;
use crate::crypto::Cipher;
use crate::storage::uid::Uid;
use anyhow::Result;
use s3db::{Backend, Cas, Collection};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::warn;

fn events(token_uid: &Uid) -> Collection {
    Collection::new_owned(format!("{INDEX_PREFIX}/pat-audit/{token_uid}")).without_history()
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TokenEvent {
    /// `format_unix_secs`-formatted.
    #[serde(default)]
    pub at: String,
    #[serde(default)]
    pub action: String,
    /// By uid, so a reader resolves the repo's current name and checks its
    /// own access to it at read time; `None` for an event about no repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_uid: Option<Uid>,
    /// The `Idempotency-Key` the request carried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

fn entry_name(at_millis: u64) -> String {
    format!("{:020}-{:08x}", u64::MAX - at_millis, rand::random::<u32>())
}

/// Milliseconds since the Unix epoch at which the entry `name` was recorded,
/// read from the name alone; `None` for a name this module did not make.
pub fn recorded_millis(name: &str) -> Option<u64> {
    let inverted = name.split_once('-')?.0.parse::<u64>().ok()?;
    Some(u64::MAX - inverted)
}

/// Records `event` (its `at` is set here) for `token_uid`. Best-effort, as
/// [`super::audit::record`]: a lost entry never fails the write it describes.
pub async fn record(backend: &dyn Backend, cipher: &Cipher, token_uid: &Uid, mut event: TokenEvent) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    event.at = super::audit::format_unix_secs(now.as_secs());
    let millis = u64::try_from(now.as_millis()).unwrap_or(u64::MAX);
    match events(token_uid)
        .put(backend, cipher, &entry_name(millis), &event, None)
        .await
    {
        Ok(Cas::Ok) => {}
        Ok(Cas::Conflict) => warn!(token = %token_uid, "key collision in a token's audit trail, entry lost"),
        Err(e) => warn!(token = %token_uid, error = %e, "couldn't write a token's audit trail"),
    }
}

/// Up to `limit` entry names of `token_uid`, newest first, starting after
/// `after`, and the name to resume after when more may follow.
///
/// # Errors
///
/// Storage failures listing the prefix; `limit` of 0 is an error too.
pub async fn page_names(
    backend: &dyn Backend,
    token_uid: &Uid,
    after: Option<&str>,
    limit: usize,
) -> Result<(Vec<String>, Option<String>)> {
    anyhow::ensure!(limit > 0, "a page holds at least one entry");
    events(token_uid).list_names_page(backend, after, limit).await
}

/// The entry `name` of `token_uid`, `None` if it is gone.
///
/// # Errors
///
/// Storage or decryption failures.
pub async fn get(backend: &dyn Backend, cipher: &Cipher, token_uid: &Uid, name: &str) -> Result<Option<TokenEvent>> {
    Ok(events(token_uid).get(backend, cipher, name).await?.0)
}

/// Takes the trail of a deleted token out of the way, each entry archived: it is
/// the only record of the `Idempotency-Key` of each write and, for those from
/// before the instance-wide trail named the token, of which one made them.
/// Best-effort: an entry left behind belongs to a token uid that is never reused.
pub async fn clear(backend: &dyn Backend, cipher: &Cipher, token_uid: &Uid) {
    let index = events(token_uid);
    let Ok(names) = index.list_names(backend).await else {
        return;
    };
    for name in names {
        let _ = index.delete(backend, cipher, &name).await;
    }
}
