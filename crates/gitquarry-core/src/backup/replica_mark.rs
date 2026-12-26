//! The object that says a bucket is a backup's replica.
//!
//! A replica outlives what its source deletes, and it is a bucket the server
//! can be started on. The deleted-repo sweep (`crate::mirror::deleted_repo_sweep`)
//! would then judge each repo by a `deleted_at` copied from the source: a
//! replica started more than a grace window after its last backup would wipe
//! repos the source may never have got to purge. So every backup marks its
//! replica, and the sweep leaves a marked bucket alone. A replica last written by
//! a version without the mark gets it from its next backup.
//!
//! Nothing here takes the mark off: a bucket that took over from its source
//! for good still holds the only copies, and whether they may start to go is
//! its operator's call.

use crate::crypto::Cipher;
use crate::storage::{Backend, is_stored};
use anyhow::{Context, Result};
use gitquarry_wire::time::unix_secs;
use s3db::Singleton;
use serde::{Deserialize, Serialize};

const MARK: Singleton = Singleton::new(".conf/replica.json");

pub const KEY: &str = MARK.key;

/// Its content is for whoever inspects the bucket; what counts is that the
/// object is there.
#[derive(Default, Serialize, Deserialize)]
struct ReplicaMark {
    /// Unix seconds of the first backup that marked the bucket.
    #[serde(default)]
    marked_at: u64,
    /// The data revision of the release whose backup found the bucket empty. `0`
    /// if it already held a replica, which an older release may have made.
    #[serde(default)]
    started_by: u32,
}

/// Marks `dest` as a replica started by the release at data revision
/// `started_by`, `0` if that isn't known. A bucket already marked is left as it is.
///
/// # Errors
///
/// The mark couldn't be read or written.
pub(crate) async fn set(dest: &dyn Backend, cipher: &Cipher, started_by: u32) -> Result<()> {
    if is_replica(dest).await? {
        return Ok(());
    }
    let mark = ReplicaMark {
        marked_at: unix_secs(),
        started_by,
    };
    // A `Conflict` is another backup that marked it first.
    let _ = MARK
        .put(dest, cipher, &mark, None)
        .await
        .context("marking the destination as a replica")?;
    Ok(())
}

/// The data revision of the release that started the replica at `dest`: no older
/// one has ever written to it. `0` if that isn't known.
///
/// # Errors
///
/// The mark couldn't be read.
pub(super) async fn started_by(dest: &dyn Backend, cipher: &Cipher) -> Result<u32> {
    let (mark, _etag) = MARK
        .get::<ReplicaMark>(dest, cipher)
        .await
        .context("reading the replica mark")?;
    Ok(mark.started_by)
}

/// Whether `backend` is marked as a replica at this moment, which no read cache
/// answers: a server started on the bucket before its first mark would go on
/// deleting from it. A mark that doesn't decrypt still counts: the caller is
/// about to delete, and an unreadable mark is no permission to.
///
/// # Errors
///
/// The bucket couldn't be read. A caller that deletes must not go on then.
pub async fn is_replica(backend: &dyn Backend) -> Result<bool> {
    is_stored(backend, KEY).await.context("looking for the replica mark")
}

/// [`is_replica`] as the read cache has it, for a page that only says so.
///
/// # Errors
///
/// The bucket couldn't be read.
pub async fn is_replica_cached(backend: &dyn Backend) -> Result<bool> {
    let (_mark, etag) = backend.get(KEY).await.context("reading the replica mark")?;
    Ok(etag.is_some())
}
