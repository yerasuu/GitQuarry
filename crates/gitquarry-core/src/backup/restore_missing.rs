//! What a repo restored by [`super::restore_repo`] needs and nobody holds.
//!
//! The restore copies what the replica has, so an object the replica never got
//! leaves no failure behind: the repo comes back and only a clone or a download
//! finds the gap. Here the restored repo is asked what it names instead.

use crate::backup::inventory;
use crate::backup::pager::KeyPages;
use crate::backup::restore_blobs::stored;
use crate::crypto::Cipher;
use crate::storage::remote::{ReleaseMeta, Remote};
use crate::storage::{Backend, get_json};
use crate::{git, mirror};
use anyhow::{Context, Result};
use std::sync::Arc;

/// One line per release asset that the replica's releases name and neither the
/// replica nor `live` holds. `repo_prefix` is `repos/<uid>/`.
pub(super) async fn release_assets(
    backup: &Arc<dyn Backend>,
    live: &dyn Backend,
    cipher: &Cipher,
    repo_prefix: &str,
) -> Result<Vec<String>> {
    let mut missing = Vec::new();
    let mut keys = KeyPages::new(Arc::clone(backup), &format!("{repo_prefix}releases/"));
    while let Some((key, _size)) = keys.next().await? {
        let Some(dir) = inventory::release_dir(&key) else {
            continue;
        };
        let (release, _etag) = get_json::<ReleaseMeta>(backup.as_ref(), &key, cipher)
            .await
            .context("reading a release of the replica")?;
        for asset in &release.assets {
            let asset_key = format!("{dir}assets/{}", asset.object_name());
            if !stored(backup.as_ref(), &asset_key).await? && !stored(live, &asset_key).await? {
                missing.push(format!("{asset_key} ({} of release {})", asset.filename, release.tag));
            }
        }
    }
    Ok(missing)
}

/// One line per LFS object that the history of the replica's refs points to and
/// neither the replica nor `live` holds. Rebuilds the repo in a temporary
/// directory, so it needs room for all its packs.
///
/// # Errors
///
/// Besides I/O, the replica lacks an object its refs reach.
pub(super) async fn lfs_objects(
    backup: &Arc<dyn Backend>,
    live: &Arc<dyn Backend>,
    cipher: &Arc<Cipher>,
    repo_prefix: &str,
) -> Result<Vec<String>> {
    let remote = Remote::new(
        Arc::clone(backup),
        repo_prefix.trim_end_matches('/').to_string(),
        Arc::clone(cipher),
    );
    let tmp = tempfile::tempdir().context("creating a temporary directory for the repo")?;
    git::init_bare(tmp.path(), mirror::stored_object_format(&remote).await?).await?;
    mirror::sync_bare_repo_from_s3(&remote, tmp.path()).await?;
    let mut oids = git::lfs_pointers(tmp.path()).await?;

    let prefix = format!("{repo_prefix}lfs/");
    for backend in [backup, live] {
        let mut keys = KeyPages::new(Arc::clone(backend), &prefix);
        while !oids.is_empty()
            && let Some((key, _size)) = keys.next().await?
        {
            if let Some(oid) = key.strip_prefix(&prefix) {
                oids.remove(oid);
            }
        }
    }
    Ok(oids.into_iter().map(|oid| format!("{prefix}{oid}")).collect())
}
