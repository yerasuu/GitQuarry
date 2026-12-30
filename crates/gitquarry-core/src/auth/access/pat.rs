//! [`PersonalAccessToken`] CRUD and secret generation/hashing — local,
//! git-smart-HTTP-only credential, separate from federation's own
//! fine-grained `AccessToken`. `PersonalAccessToken::TOKEN_HASH_INDEX`/
//! `find_by_token_hash`/`token_hash_claim_op`/`release_token_hash` come
//! from `#[entity(index)]` on the struct itself (`s3db-macros`); this
//! module adds the pieces that derive can't generate: secret
//! generation, the owner-scoped listing index, and secret resolution.
//! Mirrors `gitquarry-federation`'s `access::tokens` module as closely as
//! the two entities' shapes allow.

use crate::auth::entities::{PersonalAccessToken, PersonalAccessTokenIndexes};
use crate::migrations;
use crate::storage::INDEX_PREFIX;
use crate::storage::audit::format_unix_secs;
use crate::storage::uid::Uid;
use crate::storage::undecodable::Undecodable;
use anyhow::{Context, Result, bail};
use gitquarry_wire::hex;
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use s3db::txn::TxnOp;
use s3db::{Backend, Cipher, Collection, Entity, ErrorKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use subtle::ConstantTimeEq;

pub use gitquarry_wire::token_limits::MAX_TOKEN_LABEL_LEN as MAX_PAT_LABEL_LEN;

/// Validates a token's display label — operator-chosen free text ending up
/// in an HTML page, never an S3 key segment (the key is a fresh [`Uid`]),
/// but unbounded length is still worth rejecting up front.
pub fn validate_pat_label(label: &str) -> Result<()> {
    if label.trim().is_empty() || label.len() > MAX_PAT_LABEL_LEN {
        bail!("empty or too-long token label (max {MAX_PAT_LABEL_LEN})");
    }
    if label.contains(|c: char| c.is_control()) {
        bail!("invalid token label (control characters)");
    }
    Ok(())
}

/// 160 bits of `rand::random`, hex-encoded, prefixed `gqpat_` — distinct
/// from federation's own `token_` prefix so `git::http::authenticate` can
/// route a Basic-Auth username straight to this module (or skip it) without
/// an extra hash lookup, and so a leaked secret is visibly distinguishable
/// from a federation token in logs/support requests.
pub fn generate_secret() -> String {
    let raw: [u8; 20] = rand::random();
    format!("gqpat_{}", hex::encode(&raw))
}

/// SHA256 hex of a token secret — a plain fast digest, not Argon2: see
/// [`PersonalAccessToken::token_hash`]'s doc comment for why.
pub fn hash_token(secret: &str) -> String {
    hex::encode(&Sha256::digest(secret.as_bytes()))
}

pub(crate) fn owner_index(owner_uid: &Uid) -> Collection {
    Collection::new_owned(format!("{INDEX_PREFIX}/pat-owner/{owner_uid}")).without_history()
}

/// The entry of `token_uid` in its owner's index, for the batch that stores the
/// token: one stored without it would be hidden from its owner and not count
/// towards how many they may have.
///
/// # Errors
///
/// The uids make no storage key.
pub(crate) fn owner_index_op(owner_uid: &Uid, token_uid: &Uid) -> Result<TxnOp> {
    TxnOp::create(owner_index(owner_uid).key(token_uid.as_str())?, &())
}

/// Best-effort: an entry left behind names a token that no longer exists, which
/// whoever reads the index passes over. No copy of it is archived, since nothing
/// would ever purge one.
pub(crate) async fn remove_owner_index(backend: &dyn Backend, cipher: &Cipher, owner_uid: &Uid, token_uid: &Uid) {
    let _ = owner_index(owner_uid)
        .delete_without_archive(backend, cipher, token_uid.as_str())
        .await;
}

/// One entry per repo an API token created or forked, keyed by the token's
/// uid and named by the repo's: the only repos `domain::pat::add_created_repos`
/// lets a token add to its own scope. A token uid is never reused, so an
/// entry a failed cleanup leaves behind can never vouch for another token.
pub(crate) fn created_index(token_uid: &Uid) -> Collection {
    Collection::new_owned(format!("{INDEX_PREFIX}/pat-created/{token_uid}")).without_history()
}

/// What a token's provenance entry carries besides the fact itself.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct CreatedRepo {
    /// A path list the repo inherits once added to the token's scope. The API
    /// writes it empty, since a token confined to paths of a repo can't fork
    /// it (`api::repos` refuses that, as the fork copies the whole tree); an
    /// entry that does carry one still confines the fork it names, so a
    /// fork taken by an earlier build stays confined.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) paths: BTreeSet<String>,
}

/// Records that `token_uid` created or forked `repo_uid`. Create-only: the
/// repo uid was minted by the call that just made it, so an existing entry
/// can't be there to overwrite.
///
/// # Errors
///
/// Storage failures; the repo then stays out of what the token may add.
pub(crate) async fn record_created_repo(
    backend: &dyn Backend,
    cipher: &Cipher,
    token_uid: &Uid,
    repo_uid: &Uid,
    entry: &CreatedRepo,
) -> Result<()> {
    let _ = created_index(token_uid)
        .put(backend, cipher, repo_uid.as_str(), entry, None)
        .await?;
    Ok(())
}

/// The provenance entry for `repo_uid`, if `token_uid` created or forked it.
///
/// # Errors
///
/// Storage or decryption failures; never a missing entry.
pub(crate) async fn created_repo(
    backend: &dyn Backend,
    cipher: &Cipher,
    token_uid: &Uid,
    repo_uid: &Uid,
) -> Result<Option<CreatedRepo>> {
    Ok(created_index(token_uid)
        .get(backend, cipher, repo_uid.as_str())
        .await?
        .0)
}

/// Takes `repo_uid` out of what `token_uid` may add to its own scope, whether
/// or not it was there. No copy is archived, as in [`remove_owner_index`].
///
/// # Errors
///
/// Storage failures; the token may then still add the repo.
pub(crate) async fn forget_created_repo(
    backend: &dyn Backend,
    cipher: &Cipher,
    token_uid: &Uid,
    repo_uid: &Uid,
) -> Result<()> {
    let _ = created_index(token_uid)
        .delete_without_archive(backend, cipher, repo_uid.as_str())
        .await?;
    Ok(())
}

/// Best-effort and with no archived copy, as [`remove_owner_index`]: an entry
/// left behind names a token that no longer resolves.
pub(crate) async fn clear_created_repos(backend: &dyn Backend, cipher: &Cipher, token_uid: &Uid) {
    let index = created_index(token_uid);
    let Ok(names) = index.list_names(backend).await else {
        return;
    };
    for name in names {
        let _ = index.delete_without_archive(backend, cipher, &name).await;
    }
}

/// Every [`PersonalAccessToken`] `owner_uid` currently owns, via the owner
/// index then a per-token GET. A token count per user is expected to stay
/// small, so no separate cache on top of this.
pub async fn list_tokens_for_owner(
    backend: &dyn Backend,
    cipher: &Cipher,
    owner_uid: &Uid,
) -> Result<Vec<PersonalAccessToken>> {
    let uids = owner_index(owner_uid).list_names(backend).await?;
    let mut tokens = Vec::with_capacity(uids.len());
    for uid in uids {
        if let (Some(token), _) = PersonalAccessToken::get(backend, cipher, &uid).await? {
            tokens.push(token);
        }
    }
    tokens.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    Ok(tokens)
}

/// Every [`PersonalAccessToken`] `owner_uid` owns, for a caller that would leave
/// one working if it were missing: read from all there are, since the index
/// [`list_tokens_for_owner`] goes by can lack one. A damaged record opens nothing,
/// whoever's it was, and is left out.
///
/// # Errors
///
/// The tokens can't be listed, or one can't be fetched.
pub(crate) async fn read_every_token_of(
    backend: &dyn Backend,
    cipher: &Cipher,
    owner_uid: &Uid,
) -> Result<Vec<PersonalAccessToken>> {
    let mut tokens = read_every_token(backend, cipher).await?;
    tokens.retain(|token| token.owner_uid == *owner_uid);
    Ok(tokens)
}

/// Every token there is, whoever owns it, without the damaged ones.
///
/// # Errors
///
/// As [`read_every_token_of`].
pub(crate) async fn read_every_token(backend: &dyn Backend, cipher: &Cipher) -> Result<Vec<PersonalAccessToken>> {
    let names = PersonalAccessToken::COLLECTION.list_names(backend).await?;
    read_tokens(backend, cipher, names).await
}

/// The uids in the index of `owner_uid`, which may name tokens that are gone.
///
/// # Errors
///
/// The index can't be listed.
pub(crate) async fn indexed_token_uids(backend: &dyn Backend, owner_uid: &Uid) -> Result<Vec<String>> {
    owner_index(owner_uid).list_names(backend).await
}

/// Those of the tokens `uids` that exist and aren't damaged.
///
/// # Errors
///
/// One can't be fetched.
pub(crate) async fn read_tokens(
    backend: &dyn Backend,
    cipher: &Cipher,
    uids: Vec<String>,
) -> Result<Vec<PersonalAccessToken>> {
    let read = super::read_records("token", uids, Undecodable::Skip, |uid| async move {
        match get_pat(backend, cipher, &uid).await {
            Err(e) if ErrorKind::of(&e) == ErrorKind::Corrupt => {
                tracing::warn!(token = uid, error = %without_contents(&e), "a damaged token is left out");
                Ok(None)
            }
            read => read,
        }
    })
    .await?;
    Ok(read.items)
}

pub async fn get_pat(backend: &dyn Backend, cipher: &Cipher, uid: &str) -> Result<Option<PersonalAccessToken>> {
    Ok(PersonalAccessToken::get(backend, cipher, uid).await?.0)
}

/// Resolves a bearer secret to the [`PersonalAccessToken`] it authenticated
/// as, or `None` if the secret is unknown, revoked, or expired.
/// Re-verifies `token_hash` against the fetched record before trusting it —
/// a stale index entry left by a crashed create/revoke fails closed instead
/// of granting access.
pub async fn resolve_by_secret(
    backend: &dyn Backend,
    cipher: &Cipher,
    secret: &str,
) -> Result<Option<PersonalAccessToken>> {
    let hash = hash_token(secret);
    let Some(token) = PersonalAccessToken::find_by_token_hash(backend, cipher, &hash).await? else {
        return Ok(None);
    };
    // Constant time, like every other secret comparison here, so how long
    // this takes says nothing about how close a presented digest came.
    if !bool::from(token.token_hash.as_bytes().ct_eq(hash.as_bytes())) {
        return Ok(None);
    }
    Ok((!has_expired(&token)).then_some(token))
}

/// Whether `token` opens nothing any more; nothing brings such a token back.
pub fn has_expired(token: &PersonalAccessToken) -> bool {
    token
        .expires_at
        .as_ref()
        .is_some_and(|at| at.as_str() <= format_unix_secs(unix_secs()).as_str())
}

/// The token `uid`, once resolved by the secret that hashes to `token_hash`, as
/// `backend` has it now: `None` if it was revoked or has expired since.
pub(crate) async fn reread_pat(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &Uid,
    token_hash: &str,
) -> Result<Option<PersonalAccessToken>> {
    let stored = get_pat(backend, cipher, uid.as_str()).await?;
    Ok(stored.filter(|stored| stored.token_hash == token_hash && !has_expired(stored)))
}

/// Raises the bucket's reader floor for `token` if it needs it. To be called
/// before a write that may put a token in the new form, so that no release that
/// would spoil it ever opens the bucket; one that keeps the form the stored
/// token has doesn't need it.
///
/// # Errors
///
/// The floor couldn't be raised: `token` must not be written then.
pub(crate) async fn admit_form(backend: &dyn Backend, cipher: &Cipher, token: &PersonalAccessToken) -> Result<()> {
    if token.is_new_form() {
        migrations::raise_reader_floor(backend, cipher, migrations::TOKEN_READER_FLOOR).await?;
    }
    Ok(())
}

/// Whether `key` is where a token is stored, and not what s3db keeps beside
/// them of deleted ones.
pub(crate) fn is_token_key(key: &str) -> bool {
    key.strip_prefix(PersonalAccessToken::COLLECTION.prefix.as_ref())
        .and_then(|rest| rest.strip_prefix('/'))
        .and_then(|name| name.strip_suffix(".json"))
        .is_some_and(|name| !name.contains('/'))
}

/// [`PersonalAccessToken::is_new_form`] of the token still `sealed` at `key`, for
/// whoever copies it without writing it. One that this release can't decode
/// opens nothing, whoever reads it.
///
/// # Errors
///
/// It doesn't open under `key`.
pub(crate) fn is_sealed_in_new_form(cipher: &Cipher, key: &str, sealed: &[u8]) -> Result<bool> {
    let plain = cipher.open(key, sealed).context("decrypting the access token")?;
    Ok(rmp_serde::from_slice::<PersonalAccessToken>(&plain).is_ok_and(|token| token.is_new_form()))
}

/// Best-effort refresh of `token.last_used_at` — called on every successful
/// PAT authorization; a failure here never blocks the request that
/// triggered it. The token keeps the form it is stored in: using one never
/// takes away the way back to the release that made it.
pub(crate) async fn touch_pat_last_used(backend: &dyn Backend, cipher: &Cipher, token: &PersonalAccessToken) {
    let Ok((Some(mut fresh), etag)) = PersonalAccessToken::get(backend, cipher, token.uid.as_str()).await else {
        return;
    };
    fresh.last_used_at = Some(format_unix_secs(unix_secs()));
    let _ = fresh.put(backend, cipher, etag.as_deref()).await;
}
