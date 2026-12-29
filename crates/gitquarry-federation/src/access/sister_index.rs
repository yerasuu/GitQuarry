//! Lookups under `.conf/index/` that keep a sister's call from reading every
//! peer. Only ever a way to find a record: whoever uses one reads the
//! [`crate::entities::Peer`] itself before trusting it, so a stale entry
//! grants nothing. `crate::sister`'s reconciliation tick writes what is
//! missing, for what was stored before they existed.

use super::tokens::{INDEX_PREFIX, hash_token};
use crate::entities::Peer;
use anyhow::Result;
use gitquarry_wire::without_contents;
use s3db::{Backend, Cipher, Collection, Entity, SecondaryIndex, Segment};
use std::collections::HashSet;

/// Hash of a sister's handshake secret to that sister's name.
const SISTER_SECRET: SecondaryIndex = SecondaryIndex::new(INDEX_PREFIX, "sister-secret", Segment::Raw);

/// Makes `sister_name` the one [`sister_name_by_secret`] finds for `secret`.
pub(crate) async fn index_sister_secret(
    backend: &dyn Backend,
    cipher: &Cipher,
    secret: &str,
    sister_name: &str,
) -> Result<()> {
    let hash = hash_token(secret);
    let (indexed, etag) = SISTER_SECRET.resolve::<String>(backend, cipher, &hash).await?;
    if indexed.as_deref() != Some(sister_name) {
        // A lost race was with the same entry being written, or the next tick repeats it.
        let _ = SISTER_SECRET
            .put_raw(backend, cipher, &hash, &sister_name, etag.as_deref())
            .await?;
    }
    Ok(())
}

/// The peer that may hold `secret`, still to be checked against its record
/// and its stored secret.
pub(crate) async fn sister_name_by_secret(
    backend: &dyn Backend,
    cipher: &Cipher,
    secret: &str,
) -> Result<Option<String>> {
    Ok(SISTER_SECRET.resolve(backend, cipher, &hash_token(secret)).await?.0)
}

pub(crate) async fn forget_sister_secret(backend: &dyn Backend, secret: &str) -> Result<()> {
    SISTER_SECRET.release(backend, &hash_token(secret)).await
}

/// The names banned here on `sister_name`'s word, one empty entry each, so
/// that counting them is one listing. A crash between an entry and its ban
/// leaves the count off until [`align_sister_bans`] next runs.
///
/// Where the store hides nested keys, as MinIO does, `s3db` refuses to create
/// anything under a directory ending in `.json`, so it gets a `+` there.
async fn sister_bans(backend: &dyn Backend, sister_name: &str) -> Result<Collection> {
    let is_refused = sister_name.ends_with(".json") && backend.hides_nested_keys().await?;
    let mark = if is_refused { "+" } else { "" };
    Ok(Collection::new_owned(format!("{INDEX_PREFIX}/sister-bans/{sister_name}{mark}")).without_history())
}

pub(crate) async fn count_sister_bans(backend: &dyn Backend, sister_name: &str) -> Result<usize> {
    Ok(sister_bans(backend, sister_name)
        .await?
        .list_names(backend)
        .await?
        .len())
}

/// To be called before the ban is stored: a ban that is counted and missing
/// is safer for a cap than the reverse.
pub(crate) async fn add_sister_ban(
    backend: &dyn Backend,
    cipher: &Cipher,
    sister_name: &str,
    peer_name: &str,
) -> Result<()> {
    // A conflict is the entry being there already.
    let _ = sister_bans(backend, sister_name)
        .await?
        .put(backend, cipher, peer_name, &(), None)
        .await?;
    Ok(())
}

/// Best-effort, once the ban is gone or no longer `sister_name`'s.
pub(crate) async fn remove_sister_ban(backend: &dyn Backend, sister_name: &str, peer_name: &str) {
    if let Err(e) = delete_entry(backend, sister_name, peer_name).await {
        tracing::warn!(target: "gitquarry_federation::sister", sister = %sister_name, peer = %peer_name, error = %without_contents(&e), "a lifted sister ban still counts against its cap until the next reconciliation");
    }
}

/// Straight on the bucket: `Collection::delete` would archive the empty entry.
async fn delete_entry(backend: &dyn Backend, sister_name: &str, peer_name: &str) -> Result<()> {
    let key = sister_bans(backend, sister_name).await?.key(peer_name)?;
    let deleted = backend.delete(&key).await?;
    anyhow::ensure!(deleted.confirmed == deleted.attempted, "the bucket kept the entry");
    Ok(())
}

/// Makes the entries match the bans of `sister_name` in `peers`, all of them
/// as just listed.
pub(crate) async fn align_sister_bans(
    backend: &dyn Backend,
    cipher: &Cipher,
    sister_name: &str,
    peers: &[Peer],
) -> Result<()> {
    let counted: HashSet<String> = sister_bans(backend, sister_name)
        .await?
        .list_names(backend)
        .await?
        .into_iter()
        .collect();
    let standing: HashSet<&str> = peers
        .iter()
        .filter(|p| p.is_banned_by_sister(sister_name))
        .map(|p| p.name.as_str())
        .collect();
    for name in standing.iter().filter(|name| !counted.contains(**name)) {
        add_sister_ban(backend, cipher, sister_name, name).await?;
    }
    for name in counted.iter().filter(|name| !standing.contains(name.as_str())) {
        // Read again: the ban may have arrived after `peers` was listed.
        let (now, _) = Peer::get(backend, cipher, name).await?;
        if !now.is_some_and(|p| p.is_banned_by_sister(sister_name)) {
            delete_entry(backend, sister_name, name).await?;
        }
    }
    Ok(())
}
