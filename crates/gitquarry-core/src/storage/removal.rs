//! Deletes that must not be reported done while the object is still there.

use super::Backend;
use crate::crypto::Cipher;
use anyhow::{Context, Result, bail};
use s3db::Collection;

/// [`Collection::delete`] for a record whose survival matters: an account, a
/// credential, whatever its index entries are released after.
/// `Collection::delete` answers `Ok` when the bucket refused, or when it
/// never got as far as asking, so this asks once more and reads the result.
///
/// The second delete is also what makes the read trustworthy: every cache
/// layer drops its entry for a key on delete, so the read reaches the bucket.
///
/// # Errors
///
/// The object is still there, or whether it is couldn't be told. The caller
/// must not release anything that depends on it being gone.
pub async fn delete_confirmed(
    backend: &dyn Backend,
    cipher: &Cipher,
    collection: &Collection,
    name: &str,
) -> Result<()> {
    collection.delete(backend, cipher, name).await?;
    let key = collection.key(name)?;
    let outcome = backend.delete(&key).await?;
    if outcome.confirmed < outcome.attempted {
        bail!("the bucket refused to delete {key}");
    }
    let (_, etag) = backend.get(&key).await.context("checking that the delete landed")?;
    if etag.is_some() {
        bail!("the bucket kept {key} after deleting it");
    }
    Ok(())
}
