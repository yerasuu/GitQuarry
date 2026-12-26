//! Every mutation of an [`crate::entities::AccessToken`] goes through here —
//! federation layer 4. Same `domain`/`web` boundary [`crate::domain::peer`]'s
//! doc comment describes.

use crate::access;
use crate::entities::{AccessToken, AccessTokenIndexes};
use crate::user_error::UserError;
use anyhow::{Context, Result};
use gitquarry_wire::Uid;
use gitquarry_wire::time::{format_unix_secs, unix_secs};
use s3db::{Backend, Cas, Cipher, Entity, txn};
use std::collections::BTreeSet;

/// What a new token may do besides reading; see [`AccessToken::write`] and
/// [`AccessToken::merge`].
#[derive(Debug, Clone, Copy)]
pub struct Ceiling {
    pub write: bool,
    pub merge: bool,
}

/// A lone `write` flag never grants merging.
impl From<bool> for Ceiling {
    fn from(write: bool) -> Self {
        Ceiling { write, merge: false }
    }
}

/// Creates a token owned by `owner`, scoped to `repos` (already resolved to
/// core's own repo uids — see this crate's doc comment on why a *name* is
/// never resolved here: that needs a live lookup against core, which the
/// caller — a web handler with a `core_client::CoreClient` in hand — does
/// before calling this) plus a [`Ceiling`] and an optional expiry.
/// Returns the stored record and the one-time plaintext secret — the only
/// moment it's ever available; only `AccessToken::token_hash` survives past
/// this call. `Ok(None)` only on a fresh-uid collision (`Cas::Conflict`,
/// vanishingly rare with 160 bits of randomness). The entity write and its
/// `token_hash` index claim land in one create-only [`txn::run`] batch.
pub async fn create(
    backend: &dyn Backend,
    cipher: &Cipher,
    owner: &str,
    label: &str,
    repos: BTreeSet<Uid>,
    ceiling: impl Into<Ceiling>,
    expires_in_days: Option<u32>,
) -> Result<Option<(AccessToken, String)>> {
    access::validate_token_label(label).map_err(UserError::from_check)?;
    if repos.is_empty() {
        return Err(UserError::new("a token needs at least one repo").into());
    }

    let Ceiling { write, merge } = ceiling.into();
    let secret = access::generate_secret();
    let expires_at = expires_in_days.map(|days| format_unix_secs(unix_secs() + u64::from(days) * 86400));
    let token = AccessToken {
        uid: Uid::new(),
        owner: owner.to_string(),
        label: label.to_string(),
        token_hash: access::hash_token(&secret),
        repos,
        write,
        merge,
        created_at: format_unix_secs(unix_secs()),
        expires_at,
        last_used_at: None,
    };

    let ops = vec![
        token.create_op()?,
        token
            .token_hash_claim_op()?
            .expect("token_hash is never empty, always claims"),
    ];
    let cas = txn::run(backend, cipher, ops).await?;
    if cas == Cas::Conflict {
        return Ok(None);
    }
    access::add_owner_index(backend, cipher, owner, &token.uid).await;
    Ok(Some((token, secret)))
}

/// Every token `owner` currently owns — for the "list mine" tab.
pub async fn list_for_owner(backend: &dyn Backend, cipher: &Cipher, owner: &str) -> Result<Vec<AccessToken>> {
    access::list_tokens_for_owner(backend, cipher, owner).await
}

/// In the chain of an error of [`revoke`] that did revoke the token: only its
/// index entry or an archived copy is still in the bucket. Look for it with
/// `anyhow::Error::is`: whoever asked has to audit the revocation all the same.
#[derive(Debug)]
pub struct RevokedIncompletely;

impl std::fmt::Display for RevokedIncompletely {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the token is revoked, but something of it is still in the bucket")
    }
}

/// `Ok(false)` if `uid` doesn't exist or isn't owned by `owner` — never
/// lets one user revoke another's token by guessing a uid. Deletes the
/// token object first (fail-closed: [`access::resolve_by_token`] stops
/// finding it the instant that delete lands), then releases its
/// `token_hash` index entry and owner-listing entry. Last, it forgets the
/// copies s3db archived of deleted tokens: this one's and those any earlier
/// revocation left behind.
///
/// # Errors
///
/// A failed delete means the token is still live, so the caller must not
/// report it revoked. A failed index release after that is still an `Err`,
/// worded so the owner knows the token itself is already dead; so is a
/// failed purge of the archived copies, each holding a token's hash. Both
/// carry [`RevokedIncompletely`].
pub async fn revoke(backend: &dyn Backend, cipher: &Cipher, owner: &str, uid: &str) -> Result<bool> {
    let Some(token) = access::get_token(backend, cipher, uid).await? else {
        return Ok(false);
    };
    if token.owner != owner {
        return Ok(false);
    }
    delete_with_indexes(backend, cipher, &token).await?;
    forget_revoked(backend)
        .await
        .context(RevokedIncompletely)
        .context(UserError::translated(
            gitquarry_i18n::web::federation_tokens::token_copy_left,
        ))?;
    Ok(true)
}

/// Deletes the token, then its index entries; its archived copy stays.
///
/// # Errors
///
/// As [`revoke`]: [`RevokedIncompletely`] tells whether the token is gone.
async fn delete_with_indexes(backend: &dyn Backend, cipher: &Cipher, token: &AccessToken) -> Result<()> {
    AccessToken::COLLECTION
        .delete(backend, cipher, token.uid.as_str())
        .await
        .context(UserError::translated(
            gitquarry_i18n::web::federation_tokens::token_still_active,
        ))?;
    token
        .release_token_hash(backend, cipher)
        .await
        .context(RevokedIncompletely)
        .context(UserError::translated(
            gitquarry_i18n::web::federation_tokens::token_hash_left,
        ))?;
    access::remove_owner_index(backend, cipher, &token.owner, &token.uid).await;
    Ok(())
}

/// Forgets the copies s3db archived of revoked tokens, whoever owned them, each
/// holding a token's hash.
///
/// # Errors
///
/// Some of them are still in the bucket.
pub async fn forget_revoked(backend: &dyn Backend) -> Result<()> {
    access::history::forget_deleted_history(backend, &AccessToken::COLLECTION).await
}

/// Revokes every token `owner` holds, adding each to `revoked`, also when it
/// fails: no retry finds them again, and somebody has to audit them. Each is
/// also logged as it goes, for when `revoked` never reaches core. The
/// archived copies are left to [`forget_revoked`]: they open nothing, so one
/// that can't be purged is no reason to stop. Core calls this
/// before deleting that account: a token names its owner by username, so
/// the next account created under the name would otherwise inherit it.
/// Scans the whole collection rather than the owner index, which is
/// best-effort and may be missing an entry.
///
/// # Errors
///
/// Listing or revoking failed, so some of `owner`'s tokens may still be live;
/// or one is revoked and its index entry isn't released.
pub async fn revoke_all_for_owner(
    backend: &dyn Backend,
    cipher: &Cipher,
    owner: &str,
    revoked: &mut Vec<Uid>,
) -> Result<()> {
    for uid in AccessToken::list_keys(backend).await? {
        let Some(token) = access::get_token(backend, cipher, &uid).await? else {
            continue;
        };
        if token.owner != owner {
            continue;
        }
        let deleted = delete_with_indexes(backend, cipher, &token).await;
        if deleted.as_ref().err().is_none_or(|e| e.is::<RevokedIncompletely>()) {
            tracing::info!(target: "gitquarry_federation::tokens", owner, uid = %token.uid, "federation token revoked on core's request");
            revoked.push(token.uid);
        }
        deleted?;
    }
    Ok(())
}
