//! Settling an index claim on a value that an account keeps in its own record.
//!
//! The index and the record are two objects, so a claim is taken before the
//! record is written, and until then it looks just like one that a crash left
//! behind: another account may take it over in between. [`confirm`] is what
//! finds that out.

use super::users::get_user;
use crate::auth::entities::User;
use crate::crypto::Cipher;
use crate::storage::{Backend, Cas, cas_retry_backoff};
use anyhow::{Result, bail};
use gitquarry_wire::without_contents;
use s3db::SecondaryIndex;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// What an index stores for a claim. A type per stored shape: the entries
/// `#[entity(index)]` writes name the field differently from the hand-written
/// ones.
pub(super) trait Claim: Serialize + DeserializeOwned + Default + PartialEq {
    fn by(username: &str) -> Self;
    fn username(&self) -> &str;
}

/// Claims `raw` for `username`, taking over a claim whose account doesn't have
/// the value, by `holds`. `false` if it is another account's.
///
/// Not final until [`confirm`].
pub(super) async fn claim<C: Claim>(
    index: &SecondaryIndex,
    backend: &dyn Backend,
    cipher: &Cipher,
    raw: &str,
    username: &str,
    holds: impl Fn(&User) -> bool,
) -> Result<bool> {
    index
        .claim_self_healing(backend, cipher, raw, &C::by(username), |existing: C| async move {
            let (user, _etag) = get_user(backend, cipher, existing.username()).await?;
            Ok(user.is_some_and(|user| holds(&user)))
        })
        .await
}

/// Whether the claim on `raw` names `username`, whatever their record says.
///
/// # Errors
///
/// The claim couldn't be read.
pub(super) async fn is_claimed_by<C: Claim>(
    index: &SecondaryIndex,
    backend: &dyn Backend,
    cipher: &Cipher,
    raw: &str,
    username: &str,
) -> Result<bool> {
    let (holder, _etag) = index.resolve::<C>(backend, cipher, raw).await?;
    Ok(holder.is_some_and(|holder| holder.username() == username))
}

/// Removes `username`'s claim on `raw` although their record has the value,
/// for a claim just made that turned out to be another account's by right.
///
/// # Errors
///
/// The claim couldn't be read or deleted.
pub(super) async fn withdraw<C: Claim>(
    index: &SecondaryIndex,
    backend: &dyn Backend,
    cipher: &Cipher,
    raw: &str,
    username: &str,
) -> Result<()> {
    let (holder, etag) = index.resolve::<C>(backend, cipher, raw).await?;
    if let Some(etag) = etag.filter(|_| holder.is_some_and(|holder| holder.username() == username)) {
        // `Conflict`: another account holds it by now.
        let _ = backend.delete_cas(&index.key(raw)?, &etag).await?;
    }
    Ok(())
}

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
pub(super) async fn confirm<C: Claim>(
    index: &SecondaryIndex,
    backend: &dyn Backend,
    cipher: &Cipher,
    raw: &str,
    username: &str,
) -> Result<bool> {
    const MAX_ATTEMPTS: u32 = 5;
    let claim = C::by(username);
    for attempt in 1..=MAX_ATTEMPTS {
        let (holder, etag) = index.resolve::<C>(backend, cipher, raw).await?;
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

/// Removes the claim on `raw` if the account it names doesn't have the value,
/// by `holds`: a create-only claim, unlike a self-healing one, would lose to
/// it for good. One whose record is still being written is removed too, and
/// its owner finds out in [`confirm`].
///
/// Best-effort, as [`release_unused`] is.
pub(super) async fn release_stale<C: Claim>(
    index: &SecondaryIndex,
    backend: &dyn Backend,
    cipher: &Cipher,
    raw: &str,
    holds: impl Fn(&User) -> bool,
) {
    match index.resolve::<C>(backend, cipher, raw).await {
        Ok((Some(holder), _etag)) => release_unused::<C>(index, backend, cipher, raw, holder.username(), holds).await,
        Ok((None, _etag)) => {}
        Err(error) => tracing::warn!(
            target: "gitquarry::auth",
            index = index.kind,
            error = without_contents(&error),
            "couldn't check an index claim for staleness"
        ),
    }
}

/// Removes the claim on `raw` if it is `username`'s and `holds` says their
/// record has no such value.
///
/// Best-effort: a claim left behind is taken over by the next account that
/// asks for the value.
pub(super) async fn release_unused<C: Claim>(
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
        let (holder, etag) = index.resolve::<C>(backend, cipher, raw).await?;
        let Some(etag) = etag.filter(|_| holder.is_some_and(|holder| holder.username() == username)) else {
            return Ok(());
        };
        let (user, _etag) = get_user(backend, cipher, username).await?;
        if !user.is_some_and(|user| holds(&user)) {
            // `Conflict`: another account holds it by now.
            let _ = backend.delete_cas(&index.key(raw)?, &etag).await?;
        }
        Ok(())
    }
    .await;
    if let Err(error) = released {
        tracing::warn!(
            target: "gitquarry::auth",
            index = index.kind,
            username,
            error = without_contents(&error),
            "couldn't release an account's index claim"
        );
    }
}
