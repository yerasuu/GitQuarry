//! Removing the record of something that then didn't happen.

use anyhow::{Result, bail};
use gitquarry_core::storage::Backend;
use s3db::Collection;

/// Deletes the object of `name` and writes nothing. `Collection::delete` leaves
/// an archived copy and a tombstone next to it, which nothing would ever remove
/// from under a repo that was purged in the meantime.
///
/// # Errors
///
/// The bucket failed or refused to delete it.
pub(crate) async fn discard_record(backend: &dyn Backend, collection: &Collection, name: &str) -> Result<()> {
    let key = collection.key(name)?;
    let outcome = backend.delete(&key).await?;
    if outcome.confirmed < outcome.attempted {
        bail!("the bucket refused to delete {key}");
    }
    Ok(())
}
