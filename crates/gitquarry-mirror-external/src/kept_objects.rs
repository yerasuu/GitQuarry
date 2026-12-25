//! What a repo's mirrors can still restore, for whoever deletes packs.

use crate::{deletion, force};
use anyhow::Result;
use futures::future::BoxFuture;
use gitquarry_core::crypto::Cipher;
use gitquarry_core::maintenance::repack::KeptObject;
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::uid::Uid;

/// The objects `gitquarry repack` and a backup's retention keep although no ref
/// reaches them: those of every ref an external mirror deleted, and of every sha a
/// forced sync overwrote, that can still be restored. A
/// [`gitquarry_core::maintenance::repack::ReadKeptObjects`].
///
/// # Errors
///
/// A mirror or one of its records can't be read.
pub fn kept_objects<'a>(
    backend: &'a dyn Backend,
    cipher: &'a Cipher,
    uid: &'a Uid,
) -> BoxFuture<'a, Result<Vec<KeptObject>>> {
    Box::pin(async move {
        let deleted = deletion::restore_points(backend, cipher, uid)
            .await?
            .into_iter()
            .map(|point| KeptObject {
                reason: format!(
                    "mirror {}: {} {} deleted at {}",
                    point.mirror_id,
                    point.record.side.as_str(),
                    point.record.ref_name,
                    point.record.created_at
                ),
                sha: point.record.expected_sha,
            });
        let overwritten = force::restore_points(backend, cipher, uid)
            .await?
            .into_iter()
            .map(|point| KeptObject {
                reason: format!(
                    "mirror {}: {} {} overwritten at {}",
                    point.mirror_id,
                    point.record.side.as_str(),
                    point.record.ref_name,
                    point.record.created_at
                ),
                sha: point.record.overwritten_sha,
            });
        Ok(deleted.chain(overwritten).collect())
    })
}
