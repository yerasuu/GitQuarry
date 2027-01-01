//! Every mutation of an [`crate::entities::AccessToken`] goes through here —
//! federation layer 4. Same `domain`/`web` boundary [`crate::domain::peer`]'s
//! doc comment describes.

use crate::access;
use crate::access::history::deleted_history;
use crate::entities::{AccessToken, AccessTokenIndexes, TokenOwner};
use crate::user_error::UserError;
use anyhow::{Context, Result, ensure};
use gitquarry_wire::time::{format_unix_secs, unix_secs};
use gitquarry_wire::{AuditNote, Uid, without_contents};
use s3db::{Backend, Cas, Cipher, Entity, ErrorKind, txn};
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
    owner: &TokenOwner,
    label: &str,
    repos: BTreeSet<Uid>,
    ceiling: impl Into<Ceiling>,
    expires_in_days: Option<u32>,
) -> Result<Option<(AccessToken, String)>> {
    access::validate_token_label(label).map_err(UserError::from_check)?;
    if repos.is_empty() {
        return Err(UserError::new("a token needs at least one repo").into());
    }
    ensure!(
        !owner.uid.is_empty(),
        "the account {} has no id, so a token of its own would open nothing",
        owner.username
    );

    let Ceiling { write, merge } = ceiling.into();
    let secret = access::generate_secret();
    let expires_at = expires_in_days.map(|days| format_unix_secs(unix_secs() + u64::from(days) * 86400));
    let token = AccessToken {
        uid: Uid::new(),
        owner: owner.username.clone(),
        owner_uid: owner.uid.clone(),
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
    access::add_owner_index(backend, cipher, &owner.username, &token.uid).await;
    Ok(Some((token, secret)))
}

/// Every token `owner` currently owns — for the "list mine" tab.
pub async fn list_for_owner(backend: &dyn Backend, cipher: &Cipher, owner: &TokenOwner) -> Result<Vec<AccessToken>> {
    access::list_tokens_for_owner(backend, cipher, owner).await
}

/// In the chain of an error of [`revoke`] that did revoke the token: only its
/// index entry, or an archived copy of it or of another revoked token, is still
/// in the bucket. Look for it with
/// `anyhow::Error::is`: whoever asked has to audit the revocation all the same.
#[derive(Debug)]
pub struct RevokedIncompletely;

impl std::fmt::Display for RevokedIncompletely {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the token is revoked, but its index entry, or a sealed copy of it or of another revoked token, is still in the bucket")
    }
}

/// In the chain of an error of [`revoke`] or [`revoke_all_for_owner`] that may
/// have revoked this token: the bucket didn't confirm its delete. No retry finds
/// one that is gone, so whoever asked has to audit that.
#[derive(Debug)]
pub struct RevocationUnconfirmed(pub Uid);

impl std::fmt::Display for RevocationUnconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the bucket didn't confirm it: token {} may be revoked already",
            self.0
        )
    }
}

/// `Ok(false)` if `uid` doesn't exist or isn't owned by `owner`
/// ([`AccessToken::is_listed_for`]) — never lets one user revoke another's token by guessing a uid. Deletes the
/// token object first (fail-closed: [`access::resolve_by_token`] stops
/// finding it the instant that delete lands), then releases its
/// `token_hash` index entry and owner-listing entry. Last, it forgets the
/// copies s3db archived of deleted tokens: this one's and those any earlier
/// revocation left behind.
///
/// # Errors
///
/// A failed delete means the token is still live, so the caller must not
/// report it revoked, unless it carries [`RevocationUnconfirmed`]:
/// [`audit_note`] looks again. A failed index release after that is still an `Err`,
/// worded so the owner knows the token itself is already dead; so is a
/// failed purge of the archived copies, each holding a token's hash. Both
/// carry [`RevokedIncompletely`].
pub async fn revoke(backend: &dyn Backend, cipher: &Cipher, owner: &TokenOwner, uid: &str) -> Result<bool> {
    let Some(token) = access::get_token(backend, cipher, uid).await? else {
        return Ok(false);
    };
    if !token.is_listed_for(owner) {
        return Ok(false);
    }
    delete_with_indexes(backend, cipher, &token).await?;
    forget_revoked(backend, cipher)
        .await
        .context(RevokedIncompletely)
        .context(UserError::translated(
            gitquarry_i18n::web::federation_tokens::token_copy_left,
        ))?;
    Ok(true)
}

/// What the audit trail has to say of `owner`'s token `uid` once [`revoke`]
/// returned `outcome`: nothing if it is still there. Ask right after, since one
/// whose delete the bucket didn't confirm is looked for again.
pub async fn audit_note(
    backend: &dyn Backend,
    cipher: &Cipher,
    owner: &str,
    uid: &str,
    outcome: &Result<bool>,
) -> Option<AuditNote> {
    let is_confirmed = match outcome {
        Ok(true) => true,
        Err(e) if e.is::<RevokedIncompletely>() => true,
        Err(e) if e.is::<RevocationUnconfirmed>() => match access::get_token(backend, cipher, uid).await {
            Ok(None) => true,
            Ok(Some(_)) => return None,
            // Whatever keeps it from being read, nothing says that it is there.
            Err(_) => false,
        },
        _ => return None,
    };
    let (action, detail) = if is_confirmed {
        ("federation_token.revoke", format!("owner={owner}"))
    } else {
        (
            "federation_token.unconfirmed",
            format!("action=revoke, owner={owner}, no answer from the bucket"),
        )
    };
    Some(AuditNote {
        action: action.to_string(),
        target: uid.to_string(),
        detail: Some(detail),
    })
}

/// Deletes the token, then its index entries; its archived copy stays.
///
/// # Errors
///
/// As [`revoke`]: [`RevokedIncompletely`] says that the token is gone, and
/// [`RevocationUnconfirmed`] that it may be.
async fn delete_with_indexes(backend: &dyn Backend, cipher: &Cipher, token: &AccessToken) -> Result<()> {
    if let Err(e) = AccessToken::COLLECTION
        .delete(backend, cipher, token.uid.as_str())
        .await
    {
        // Any other kind says that nothing was deleted. A lost answer has no
        // kind of its own: the driver leaves it unclassified.
        let may_be_gone = matches!(ErrorKind::of(&e), ErrorKind::Unconfirmed | ErrorKind::Other);
        let e = if may_be_gone {
            e.context(RevocationUnconfirmed(token.uid.clone()))
        } else {
            e
        };
        return Err(e.context(UserError::translated(
            gitquarry_i18n::web::federation_tokens::token_still_active,
        )));
    }
    access::remove_owner_index(backend, cipher, &token.owner, &token.uid).await;
    token
        .release_token_hash(backend, cipher)
        .await
        .context(RevokedIncompletely)
        .context(UserError::translated(
            gitquarry_i18n::web::federation_tokens::token_hash_left,
        ))?;
    Ok(())
}

/// Forgets the copies s3db archived of revoked federation tokens, whoever owned
/// them, each holding a token's hash. First it releases the index entry of each, which a
/// revocation may have left: once its token is gone, the copy is all that says
/// which entry that is, so a copy stays for as long as its entry does. One that
/// another revocation archives meanwhile is left to that one's own purge.
///
/// # Errors
///
/// Some of them, copies or index entries, are still in the bucket.
pub async fn forget_revoked(backend: &dyn Backend, cipher: &Cipher) -> Result<()> {
    let tokens = &AccessToken::COLLECTION;
    let history = deleted_history(backend, tokens).await?;
    let mut released = Vec::with_capacity(history.copies.len() + history.lone_times.len());
    // A time too: its copy may have been archived since the listing.
    for (uid, version) in history.copies.iter().chain(&history.lone_times) {
        match release_hash_of(backend, cipher, uid, version).await {
            Ok(()) => released.push((uid, version)),
            Err(e) => {
                tracing::warn!(target: "gitquarry_federation::tokens", uid, error = %without_contents(&e), "index entry of a revoked federation token not released");
            }
        }
    }
    // Only those: listed anew, they could include a copy whose index entry
    // nobody has released, and nothing else would name that entry.
    for (uid, version) in released {
        tokens.forget_history_version(backend, uid, version).await?;
    }
    let left = tokens.list_deleted_names(backend).await?.len();
    anyhow::ensure!(
        left == 0,
        "archived copies of {left} revoked federation token(s), and maybe their index entries, are still there: the \
         next purge retries"
    );
    Ok(())
}

/// Releases the index entry that an archived copy of a deleted token names. A
/// copy that can't be opened names none, now or on any later try.
async fn release_hash_of(backend: &dyn Backend, cipher: &Cipher, uid: &str, version: &str) -> Result<()> {
    match AccessToken::COLLECTION
        .get_version::<AccessToken>(backend, cipher, uid, version)
        .await
    {
        Ok(Some(token)) => token.release_token_hash(backend, cipher).await.map(drop),
        Ok(None) => Ok(()),
        Err(e) if ErrorKind::of(&e) == ErrorKind::Corrupt => Ok(()),
        Err(e) => Err(e),
    }
}

/// Revokes every token `owner` holds, adding each to `revoked`, also when it
/// fails: no retry finds them again, and somebody has to audit them. Each is
/// also logged as it goes, for when `revoked` never reaches core. The index
/// entries it can't release and the archived copies are left to
/// [`forget_revoked`]: they open nothing, so they are no reason to stop. Core
/// calls this before deleting that account or creating it. By username, whichever account made
/// them: no token may outlive its account, nor wait under the name for the next one.
/// Scans the whole collection rather than the owner index, which is
/// best-effort and may be missing an entry.
///
/// # Errors
///
/// Listing or revoking failed, so some of `owner`'s tokens may still be live.
/// [`RevocationUnconfirmed`] names the one it stopped at if that one may be gone
/// all the same.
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
        let is_gone = deleted.as_ref().err().is_none_or(|e| e.is::<RevokedIncompletely>());
        if is_gone {
            tracing::info!(target: "gitquarry_federation::tokens", owner, uid = %token.uid, "federation token revoked on core's request");
            revoked.push(token.uid);
        } else {
            deleted?;
        }
    }
    Ok(())
}
