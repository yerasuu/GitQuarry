//! Append-only, chronologically-keyed thread storage for issue comments —
//! duplicated from `gitquarry_core::storage::thread` rather than depending
//! on `gitquarry-core` for it (`docs/tracker-binary-split-concept.md`'s own
//! "cheap to duplicate a few lines" reasoning): fully generic over
//! `s3db::Backend`/`s3db_crypto::Cipher`/`s3db::Collection`, no
//! `gitquarry-core`-specific logic at all.

use super::READ_CONCURRENCY;
use anyhow::{Result, bail};
use futures::stream::{self, StreamExt};
use s3db::{Backend, Cas, Collection};
use s3db_crypto::Cipher;
use serde::Serialize;
use std::sync::Arc;

fn thread_key(at_nanos: u128) -> String {
    format!("{at_nanos:032}-{:08x}", rand::random::<u32>())
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

/// Appends `value` under a fresh [`thread_key`] — same "a `Cas::Conflict`
/// here can only mean a key collision" contract as core's own.
pub async fn append_to_thread<T: Serialize + Sync>(
    collection: &Collection,
    backend: &dyn Backend,
    cipher: &Cipher,
    value: &T,
    what: &str,
) -> Result<()> {
    let key = thread_key(now_nanos());
    match collection.put(backend, cipher, &key, value, None).await? {
        Cas::Ok => Ok(()),
        Cas::Conflict => {
            bail!("key collision writing a {what} (nanos+random collision, extremely unlikely)")
        }
    }
}

/// Every object in an append-only thread collection, oldest first: fetched
/// concurrently, at most [`READ_CONCURRENCY`] at a time, and yielded in the
/// original (already-chronological) listing order rather than by completion
/// order, each with its key and its etag. An object that fails to read is
/// left out.
pub async fn list_thread<T: serde::de::DeserializeOwned + Default>(
    collection: Collection,
    backend: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
) -> Result<Vec<(String, T, Option<String>)>> {
    let names = collection.list_names(backend.as_ref()).await?;
    let collection = &collection;
    Ok(stream::iter(names)
        .map(|name| async move {
            let result = collection.get::<T>(backend.as_ref(), cipher, &name).await;
            (name, result)
        })
        .buffered(READ_CONCURRENCY)
        .filter_map(|(name, result)| async move {
            match result {
                Ok((Some(value), etag)) => Some((name, value, etag)),
                _ => None,
            }
        })
        .collect()
        .await)
}
