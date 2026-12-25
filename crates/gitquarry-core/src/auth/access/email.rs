//! Claims on an account's primary `email` ([`User::EMAIL_INDEX`]), and the
//! secondary-email index — self-service additional emails
//! ([`crate::auth::entities::User::secondary_emails`]), separate from the
//! single `email` OIDC identity field
//! ([`super::pubkey::resolve_by_email`]). Same hand-rolled
//! [`s3db::SecondaryIndex`] shape [`super::pubkey::PUBKEY_INDEX`] uses, for
//! the same reason: a `BTreeSet` of values, each independently claimed, is
//! outside what `#[entity(index)]`'s one-field-one-index derive can express.

use super::pubkey::UsernamePointer;
use super::username_claim::{self, Claim};
use super::users::get_user;
use crate::auth::entities::{User, UserIndexes};
use crate::crypto::Cipher;
use crate::storage::{Backend, INDEX_PREFIX};
use anyhow::Result;
use s3db::{SecondaryIndex, Segment};
use serde::{Deserialize, Serialize};

pub(crate) const SECONDARY_EMAIL_INDEX: SecondaryIndex =
    SecondaryIndex::new(INDEX_PREFIX, "secondary-email", Segment::Base64);

/// An entry of [`User::EMAIL_INDEX`] as the claims `#[entity(index)]`
/// generates store it.
#[derive(Default, PartialEq, Serialize, Deserialize)]
pub(super) struct EmailPointer {
    key: String,
}

impl Claim for EmailPointer {
    fn by(username: &str) -> Self {
        Self {
            key: username.to_string(),
        }
    }

    fn username(&self) -> &str {
        &self.key
    }
}

/// Claims `email` as `username`'s primary address, taking over a claim whose
/// account doesn't have it — same contract [`super::pubkey::claim_pubkey`]
/// has, [`confirm_email`] included. Knows nothing of secondary addresses.
pub(crate) async fn claim_email(backend: &dyn Backend, cipher: &Cipher, email: &str, username: &str) -> Result<bool> {
    username_claim::claim::<EmailPointer>(&User::EMAIL_INDEX, backend, cipher, email, username, |user| {
        user.email.as_deref() == Some(email)
    })
    .await
}

/// Settles [`claim_email`] once `username`'s record has the address — same
/// contract [`super::pubkey::confirm_pubkey`] has, except that `false` also
/// means it became somebody's secondary address meanwhile, `username`'s own
/// included. The claim is still `username`'s then: release it once the record
/// doesn't have the address.
///
/// The two kinds of address have an index each, so neither claim stops the
/// other. Both sides look at the other index after their record is written, so
/// the last to write sees the first; two that see each other both give up.
///
/// # Errors
///
/// A claim couldn't be read or written, or kept changing.
pub(crate) async fn confirm_email(backend: &dyn Backend, cipher: &Cipher, email: &str, username: &str) -> Result<bool> {
    Ok(
        username_claim::confirm::<EmailPointer>(&User::EMAIL_INDEX, backend, cipher, email, username).await?
            && resolve_by_secondary_email(backend, cipher, email).await?.is_none(),
    )
}

/// Best-effort delete of `username`'s claim on a primary address — same
/// conditions and ordering [`super::pubkey::release_pubkey`] documents.
pub(crate) async fn release_email(backend: &dyn Backend, cipher: &Cipher, email: &str, username: &str) {
    username_claim::release_unused::<EmailPointer>(&User::EMAIL_INDEX, backend, cipher, email, username, |user| {
        user.email.as_deref() == Some(email)
    })
    .await;
}

/// [`super::pubkey::release_stale_pubkey`] for a primary address.
pub(crate) async fn release_stale_email(backend: &dyn Backend, cipher: &Cipher, email: &str) {
    username_claim::release_stale::<EmailPointer>(&User::EMAIL_INDEX, backend, cipher, email, |user| {
        user.email.as_deref() == Some(email)
    })
    .await;
}

/// Resolves a secondary email to its `User`, or `None` if nothing genuinely
/// claims it — same hint-then-reverify shape
/// [`super::pubkey::resolve_by_fingerprint`] uses.
pub async fn resolve_by_secondary_email(backend: &dyn Backend, cipher: &Cipher, email: &str) -> Result<Option<User>> {
    let (pointer, _etag) = SECONDARY_EMAIL_INDEX
        .resolve::<UsernamePointer>(backend, cipher, email)
        .await?;
    let Some(pointer) = pointer else { return Ok(None) };
    let (user, _etag) = get_user(backend, cipher, &pointer.username).await?;
    Ok(user.filter(|u| u.secondary_emails.contains(email)))
}

/// Tries the primary `email` first (the common case: most accounts commit
/// with the address they logged in with), then every claimed secondary one
/// — what commit-author-email matching (avatar fallback, GPG-signer
/// candidate resolution) actually wants: "does *any* address this account
/// owns match", not just the one OIDC identity field.
pub async fn resolve_by_any_email(backend: &dyn Backend, cipher: &Cipher, email: &str) -> Result<Option<User>> {
    if let Some(user) = super::pubkey::resolve_by_email(backend, cipher, email).await? {
        return Ok(Some(user));
    }
    resolve_by_secondary_email(backend, cipher, email).await
}

/// Claims the secondary-email index entry for `username`, self-healing a
/// stale claim — same contract [`super::pubkey::claim_pubkey`] has.
/// `Ok(false)` if `email` already belongs to anyone as either a primary
/// `email` or a secondary one — checked via [`resolve_by_any_email`], so a
/// primary-email collision is rejected too.
///
/// Re-claiming an address that is *already one of this same account's
/// secondaries* is the one idempotent case, and returns `Ok(true)` without
/// writing anything. An account's own **primary** deliberately is not:
/// the two live in different indexes, so treating it as claimed would let
/// the caller list the address in `secondary_emails` while nothing ever
/// claimed it on this side — leaving an address the account shows but
/// [`resolve_by_secondary_email`] can't resolve, and that a *different*
/// account is then free to claim.
pub async fn claim_secondary_email(
    backend: &dyn Backend,
    cipher: &Cipher,
    email: &str,
    username: &str,
) -> Result<bool> {
    if let Some(existing) = resolve_by_any_email(backend, cipher, email).await? {
        return Ok(existing.username == username && existing.secondary_emails.contains(email));
    }
    username_claim::claim::<UsernamePointer>(&SECONDARY_EMAIL_INDEX, backend, cipher, email, username, |user| {
        user.secondary_emails.contains(email)
    })
    .await
}

/// Settles [`claim_secondary_email`] once `username`'s record lists the
/// address — same contract as [`confirm_email`], with `false` for an address
/// that became somebody's primary one.
///
/// # Errors
///
/// A claim couldn't be read or written, or kept changing.
pub async fn confirm_secondary_email(
    backend: &dyn Backend,
    cipher: &Cipher,
    email: &str,
    username: &str,
) -> Result<bool> {
    Ok(
        username_claim::confirm::<UsernamePointer>(&SECONDARY_EMAIL_INDEX, backend, cipher, email, username).await?
            && super::pubkey::resolve_by_email(backend, cipher, email).await?.is_none(),
    )
}

/// Best-effort delete of `username`'s claim on a secondary email — same
/// conditions and ordering [`super::pubkey::release_pubkey`] documents.
pub async fn release_secondary_email(backend: &dyn Backend, cipher: &Cipher, email: &str, username: &str) {
    username_claim::release_unused::<UsernamePointer>(
        &SECONDARY_EMAIL_INDEX,
        backend,
        cipher,
        email,
        username,
        |user| user.secondary_emails.contains(email),
    )
    .await;
}
