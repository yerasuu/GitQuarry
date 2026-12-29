//! What keeps a backup from closing a replica to the release that made it.
//!
//! A replica that an older release wrote is the way back to that release once
//! the live bucket's reader floor is above it ([`crate::migrations`]). Writing
//! to it what the live bucket holds now raises its floor too, so a run refuses
//! to, unless its caller asks for exactly that ([`ReplicaFloor::Raise`]).
//!
//! A replica this release started from an empty destination was never a way back
//! to an older one, so its floor follows the source's: [`replica_mark`] records
//! which release that was.

use crate::backup::replica_mark;
use crate::crypto::Cipher;
use crate::migrations::{self, CURRENT_DATA_VERSION, DATA_VERSION_KEY};
use crate::storage::Backend;
use crate::storage::uncached::Uncached;
use anyhow::{Context, Result, bail};
use std::sync::Arc;

/// The flag of `gitquarry backup` that asks for [`ReplicaFloor::Raise`].
pub const RAISE_FLAG: &str = "--raise-replica-floor";

/// What a run does with a replica whose reader floor is below the source's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReplicaFloor {
    /// Refuses to write to it.
    #[default]
    Keep,
    /// Writes to it, so the releases below the source's floor can't open it any
    /// more. Once is enough: the next runs find it at the floor they need.
    Raise,
}

/// Lets a run write to `dest`, which carries the source's encryption config, and
/// marks it as a replica at the source's reader floor before anything is copied.
/// Returns the highest floor that the run may leave there: the source's can still
/// rise while it is copied.
///
/// Call it once the refs to copy have been read. A write raises the source's
/// floor before any ref names what it stored, so none of those refs needs a
/// floor above the one judged here.
///
/// # Errors
///
/// `dest` has a lower floor than the source and `policy` keeps it, with no object
/// written; or a bucket failed. The file of a `redb` bucket has changed all the
/// same: the engine writes to it on opening it.
pub(super) async fn admit(
    src: &Arc<dyn Backend>,
    cipher: &Cipher,
    dest: &dyn Backend,
    policy: ReplicaFloor,
) -> Result<u32> {
    // Past the read cache: another process may have just raised it.
    let required = migrations::stored_version(&Uncached(Arc::clone(src)), cipher)
        .await
        .context("reading the source's data version")?
        .min_reader;
    let is_new = is_new(dest).await?;
    let held = held(dest, cipher).await?;
    let ceiling = match held {
        Some(held) if policy == ReplicaFloor::Keep && !is_new => {
            held.max(replica_mark::started_by(dest, cipher).await?)
        }
        _ => CURRENT_DATA_VERSION,
    };
    if required > ceiling {
        bail!(
            "no object was written to this replica: its reader floor is {} and this backup would raise it to {required}, \
             so the older releases that can open it now, and that can't open the live bucket any more, would lose their \
             only way back. To keep it, back up to another destination; to give it up, run `gitquarry backup \
             {RAISE_FLAG}` once by hand (with --dest if it isn't the configured destination), and the next backups, \
             scheduled ones included, go on as usual",
            held.unwrap_or_default()
        );
    }
    replica_mark::set(dest, cipher, if is_new { CURRENT_DATA_VERSION } else { 0 }).await?;
    if held.is_some_and(|held| held < required) {
        migrations::raise_reader_floor(dest, cipher, required)
            .await
            .context("raising the replica's reader floor")?;
    }
    Ok(ceiling)
}

/// Whether `dest` holds nothing but the encryption config, which every run puts
/// there first.
async fn is_new(dest: &dyn Backend) -> Result<bool> {
    let page = dest.list_page("", None, 2).await.context("listing the destination")?;
    Ok(page
        .entries
        .iter()
        .all(|(key, _size)| key == s3db::bootstrap::ENCRYPTION_META_KEY))
}

/// The replica's reader floor, `None` if its data version can't be read: no
/// release that enforces a floor opens it then, and the copy repairs it.
///
/// # Errors
///
/// The bucket failed, which says nothing about the floor.
pub(super) async fn held(dest: &dyn Backend, cipher: &Cipher) -> Result<Option<u32>> {
    dest.get(DATA_VERSION_KEY)
        .await
        .context("reading the replica's data version")?;
    let stored = migrations::stored_version(dest, cipher).await.ok();
    Ok(stored.map(|stored| stored.min_reader))
}
