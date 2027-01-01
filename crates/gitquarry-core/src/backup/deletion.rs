//! Keeps a backup of a soft-deleted repo from getting that repo purged.
//!
//! `mirror::deleted_repo_sweep` wipes every repo whose `deleted_at` is past its
//! grace window, as soon as the server starts. A backup taken inside that window
//! carries the old `deleted_at`, and by the time it is used the window is over.

use crate::backup::inventory;
use crate::backup::pager::KeyPages;
use crate::backup::report::BackupRun;
use crate::crypto::Cipher;
use crate::storage::entities::RepoConfig;
use crate::storage::uid::Uid;
use crate::storage::{Backend, is_stored, settings};
use anyhow::{Context, Result};
use gitquarry_wire::time::unix_secs;
use gitquarry_wire::without_contents;
use std::sync::Arc;
use tracing::warn;

/// A repo that the restored snapshot holds as deleted.
#[derive(Debug)]
pub struct RestoredDeletion {
    pub uid: Uid,
    /// Its full name in the snapshot.
    pub name: String,
    pub outcome: DeletionOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletionOutcome {
    /// The live repo isn't deleted, and stays that way.
    KeptLive,
    /// It comes back deleted, or stays so, as if deleted at the moment of the
    /// restore: it can be recovered for a whole grace window.
    GraceRestarted,
}

fn deleted_now(config: RepoConfig) -> RepoConfig {
    RepoConfig {
        deleted_at: Some(unix_secs()),
        // The claim of a purge that isn't running here: kept, it would make the
        // deletion impossible to undo.
        purge_started_at: None,
        ..config
    }
}

/// `held`, which the backup has as deleted, as `outcome` leaves it.
pub(super) fn settled(held: RepoConfig, outcome: DeletionOutcome) -> RepoConfig {
    match outcome {
        DeletionOutcome::KeptLive => RepoConfig {
            deleted_at: None,
            purge_started_at: None,
            ..held
        },
        DeletionOutcome::GraceRestarted => deleted_now(held),
    }
}

/// Takes off the replica's deleted-repo index each repo that isn't on the
/// source's any more. The replica never loses what the source purged, and with
/// the entry still there, serving the replica would purge it at once.
///
/// The repo stays deleted at the replica, where it can be restored; nothing
/// purges it on its own. A failure is counted in `run`.
///
/// # Errors
///
/// The replica's index can't be listed.
pub(crate) async fn release_purged(
    src: &dyn Backend,
    dest: &Arc<dyn Backend>,
    cipher: &Cipher,
    run: &mut BackupRun,
) -> Result<()> {
    let prefix = settings::deleted_index_prefix();
    let mut keys = KeyPages::new(Arc::clone(dest), &prefix);
    while let Some((key, _size)) = keys.next().await? {
        // Not `.deleted/` or `.history/`, the collection's own bookkeeping.
        let Some(uid) = key
            .strip_prefix(&prefix)
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|uid| !uid.contains('/'))
        else {
            continue;
        };
        if let Err(e) = release_one(src, dest.as_ref(), cipher, &key, uid).await {
            run.count_failure(inventory::classify(&key), &key, &without_contents(&e));
        }
    }
    Ok(())
}

async fn release_one(src: &dyn Backend, dest: &dyn Backend, cipher: &Cipher, key: &str, uid: &str) -> Result<()> {
    if is_stored(src, key).await.context("looking for the source object")? {
        return Ok(());
    }
    // Only a convenience for whoever restores the repo there, so it must not
    // keep the entry in place, which is what gets the repo purged.
    if let Err(e) = restart_grace(dest, cipher, uid).await {
        warn!(repo = %uid, error = %without_contents(&e), "couldn't reset the deletion of a purged repo at the replica");
    }
    let deleted = dest.delete(key).await.and_then(crate::storage::all_deleted);
    deleted.context("taking the repo off the replica's deleted-repo index")
}

async fn restart_grace(dest: &dyn Backend, cipher: &Cipher, uid: &str) -> Result<()> {
    if let Some((config, etag)) = settings::find_repo_config(dest, uid, cipher).await?
        && config.deleted_at.is_some()
    {
        // `Conflict`: another backup is resetting it too.
        let _ = settings::put_repo_config(dest, uid, &deleted_now(config), Some(&etag), cipher).await?;
    }
    Ok(())
}
