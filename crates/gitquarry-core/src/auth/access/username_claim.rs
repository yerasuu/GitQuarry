//! Settling an index claim on a value that an account keeps in its own record.
//!
//! The index and the record are two objects, so a claim is taken before the
//! record is written, and until then it looks just like one that a crash left
//! behind: another account may take it over in between. [`confirm`] is what
//! finds that out.

use super::pubkey::UsernamePointer;
use super::users::get_user;
use crate::auth::entities::User;
use crate::crypto::Cipher;
use crate::storage::{Backend, Cas, cas_retry_backoff};
use anyhow::{Result, bail};
use s3db::SecondaryIndex;

/// Settles `username`'s claim on `raw` once their record holds the value:
/// `false` if another account took the claim over before that, and then the
/// value has to leave `username`'s record.
///
/// Rewrites the claim rather than only reading it: whoever judged it stale
/// just before the record was written is about to write over the etag they
/// read, and only a new etag stops them.
///
/// # Errors
///
/// The claim couldn't be read or written, or kept changing.
pub(super) async fn confirm(
    index: &SecondaryIndex,
    backend: &dyn Backend,
    cipher: &Cipher,
    raw: &str,
    username: &str,
) -> Result<bool> {
    const MAX_ATTEMPTS: u32 = 5;
    let claim = UsernamePointer {
        username: username.to_string(),
    };
    for attempt in 1..=MAX_ATTEMPTS {
        let (holder, etag) = index.resolve::<UsernamePointer>(backend, cipher, raw).await?;
        if holder.is_some_and(|holder| holder != claim) {
            return Ok(false);
        }
        match index.put_raw(backend, cipher, raw, &claim, etag.as_deref()).await? {
            Cas::Ok => return Ok(true),
            Cas::Conflict => cas_retry_backoff(attempt).await,
        }
    }
    bail!("the claim of {username} on {raw} kept changing concurrently")
}

/// Removes the claim on `raw` if it is `username`'s and `holds` says their
/// record has no such value.
///
/// Best-effort: a claim left behind is taken over by the next account that
/// asks for the value.
pub(super) async fn release_unused(
    index: &SecondaryIndex,
    backend: &dyn Backend,
    cipher: &Cipher,
    raw: &str,
    username: &str,
    holds: impl Fn(&User) -> bool,
) {
    let released: Result<()> = async {
        // The claim before the record: an edit that stores the value after the
        // record is read confirms the claim, and then this etag no longer
        // deletes it.
        let (holder, etag) = index.resolve::<UsernamePointer>(backend, cipher, raw).await?;
        let Some(etag) = etag.filter(|_| holder.is_some_and(|holder| holder.username == username)) else {
            return Ok(());
        };
        let (user, _etag) = get_user(backend, cipher, username).await?;
        if !user.is_some_and(|user| holds(&user)) {
            // `Conflict`: another account holds it by now.
            backend.delete_cas(&index.key(raw)?, &etag).await?;
        }
        Ok(())
    }
    .await;
    if let Err(error) = released {
        tracing::warn!(
            target: "gitquarry::auth",
            index = index.kind,
            username,
            error = format!("{error:#}"),
            "couldn't release an account's index claim"
        );
    }
}
