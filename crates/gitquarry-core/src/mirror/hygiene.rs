//! Keeps a mirror's `objects/pack` an exact copy of the bucket's pack set.
//!
//! A mirror is a cache of the bucket: [`super::sync_bare_repo_from_s3`] decides what to download by pack
//! *name*, so any pack git writes on its own (an auto-gc folding packs after a push, a maintenance run)
//! hides the bucket's packs behind a name the bucket doesn't have, and the next sync downloads them all
//! again.

use crate::git;
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::path::Path;

/// Extensions git stores next to `pack-<hash>.pack`; all of them go with the pack.
const PACK_SIBLINGS: [&str; 7] = ["idx", "rev", "bitmap", "keep", "promisor", "mtimes", "pack"];

/// Removes every local pack whose name `listed` (the bucket's pack names) doesn't hold, then any
/// multi-pack-index, which names packs and goes stale with them. Returns how many packs it removed.
///
/// A pack with a `.keep` file is left alone: something in the repository asked for it to stay. Only
/// `objects/pack` is touched, and loose objects never are. The caller must hold the mirror's exclusive
/// lock and have applied the manifest's refs first, so that nothing a ref needs lives only in a pack
/// removed here.
pub(super) async fn prune_unlisted_packs(bare_repo: &Path, listed: &HashSet<String>) -> Result<usize> {
    let dir = git::objects_pack_dir(bare_repo);
    let stale: Vec<String> = git::local_pack_names(bare_repo)
        .await?
        .into_iter()
        .filter(|name| !listed.contains(name))
        .collect();
    let mut removed = 0;
    for name in stale {
        if tokio::fs::try_exists(dir.join(format!("{name}.keep"))).await? {
            continue;
        }
        // `.idx` first: git only sees a pack through its index, so a reader that races the removal
        // finds no pack rather than a half-deleted one.
        for ext in PACK_SIBLINGS {
            remove_if_present(&dir.join(format!("{name}.{ext}"))).await?;
        }
        removed += 1;
    }
    if removed > 0 {
        let mut entries = tokio::fs::read_dir(&dir)
            .await
            .with_context(|| format!("reading {}", dir.display()))?;
        while let Some(entry) = entries.next_entry().await? {
            if entry.file_name().to_string_lossy().starts_with("multi-pack-index") {
                remove_if_present(&entry.path()).await?;
            }
        }
        let midx = dir
            .parent()
            .map(|objects| objects.join("info").join("multi-pack-index"));
        if let Some(midx) = midx {
            remove_if_present(&midx).await?;
        }
    }
    Ok(removed)
}

async fn remove_if_present(path: &Path) -> Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}
