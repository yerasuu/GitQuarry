//! Purging what a revoked token leaves in the bucket: the copy s3db archives
//! of it, and the index entry of its hash, which only that copy still names.

use crate::storage::history::deleted_history;
use anyhow::{Result, ensure};
use gitquarry_wire::without_contents;
use s3db::{Backend, Cipher, Entity, ErrorKind};

/// A token stored under a uid that is never used again, and found by the hash
/// of its secret.
pub(crate) trait HashedToken: Entity {
    /// Empty in a record that has none, which no index entry was made for.
    fn hash(&self) -> &str;

    /// Deletes the index entry of [`Self::hash`] if it leads to this token.
    fn release_hash(&self, backend: &dyn Backend, cipher: &Cipher) -> impl Future<Output = Result<bool>> + Send;
}

/// Forgets the copies s3db archived of revoked `T`s, whoever owned them, each
/// holding a token's hash. First it releases the index entry of each, which a
/// revocation may have left: once its token is gone, the copy is all that says
/// which entry that is, so a copy stays for as long as its entry does. One that
/// another revocation archives meanwhile is left to that one's own purge.
///
/// # Errors
///
/// Some of them, copies or index entries, are still in the bucket.
pub(crate) async fn forget_revoked<T: HashedToken>(backend: &dyn Backend, cipher: &Cipher) -> Result<()> {
    let tokens = &T::COLLECTION;
    let history = deleted_history(backend, tokens).await?;
    let mut released = Vec::with_capacity(history.copies.len() + history.lone_times.len());
    // A time too: its copy may have been archived since the listing.
    for (uid, version) in history.copies.iter().chain(&history.lone_times) {
        match release_hash_of::<T>(backend, cipher, uid, version).await {
            Ok(()) => released.push((uid, version)),
            Err(e) => {
                tracing::warn!(target: "gitquarry_core::revoked_tokens", collection = %tokens.prefix, uid, error = %without_contents(&e), "index entry of a revoked token not released");
            }
        }
    }
    // Only those: listed anew, they could include a copy whose index entry
    // nobody has released, and nothing else would name that entry.
    for (uid, version) in released {
        tokens.forget_history_version(backend, uid, version).await?;
    }
    let left = tokens.list_deleted_names(backend).await?.len();
    ensure!(
        left == 0,
        "archived copies of {left} revoked token(s), and maybe their index entries, are still under {}/.history/: the \
         next purge retries",
        tokens.prefix
    );
    Ok(())
}

/// Releases the index entry that an archived copy of a deleted token names. A
/// copy that can't be opened names none, now or on any later try.
async fn release_hash_of<T: HashedToken>(
    backend: &dyn Backend,
    cipher: &Cipher,
    uid: &str,
    version: &str,
) -> Result<()> {
    match T::COLLECTION.get_version::<T>(backend, cipher, uid, version).await {
        Ok(Some(token)) if !token.hash().is_empty() => token.release_hash(backend, cipher).await.map(drop),
        Ok(_) => Ok(()),
        Err(e) if ErrorKind::of(&e) == ErrorKind::Corrupt => Ok(()),
        Err(e) => Err(e),
    }
}
