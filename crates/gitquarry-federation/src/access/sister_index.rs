//! Lookups under `.conf/index/` that keep a sister's call from reading every
//! peer. Only ever a way to find a record: whoever uses one reads the
//! [`crate::entities::Peer`] itself before trusting it, so a stale entry
//! grants nothing. `crate::sister`'s reconciliation tick writes what is
//! missing, for what was stored before they existed.

use super::tokens::hash_token;
use anyhow::Result;
use s3db::{Backend, Cipher, SecondaryIndex, Segment};

/// Hash of a sister's handshake secret to that sister's name.
const SISTER_SECRET: SecondaryIndex = SecondaryIndex::new(".conf/index", "sister-secret", Segment::Raw);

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
