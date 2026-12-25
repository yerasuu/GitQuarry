//! `gitquarry fsck --git`: does every object a repo's refs reach exist in the
//! bucket's packs? Rebuilds a throwaway local copy the way a clone would see
//! it and asks git (`fsck --connectivity-only`); a pack lost or truncated in
//! the bucket shows up here, not on the first clone of that repo.
//!
//! The rebuild goes under `tmp_dir` (default: the system temp dir, often a
//! tmpfs) and holds the repo's whole packs, so a big repo needs that much free
//! space; no free-space pre-check is done because reading it takes `unsafe`
//! (`statvfs`), which the workspace forbids, and no dependency offers it.
//! Only the git child is time-limited, not the download.
//!
//! Report only: whatever is wrong needs a human to decide (restore a backup,
//! re-push), so nothing is repaired or deleted.

use anyhow::{Context, Result, bail};
use gitquarry_core::crypto::Cipher;
use gitquarry_core::storage::remote::Remote;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{self, Backend};
use gitquarry_core::{git, mirror, validate};
use gitquarry_wire::without_contents;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// Where the rebuilds go and how long git may take on each.
pub(super) struct Limits {
    pub tmp_dir: Option<PathBuf>,
    pub timeout: Duration,
}

pub(super) async fn run(backend: Arc<dyn Backend>, cipher: Cipher, repo: Option<&str>, limits: &Limits) -> Result<()> {
    if let Some(dir) = &limits.tmp_dir
        && !dir.is_dir()
    {
        bail!("--tmp-dir {} isn't an existing directory", dir.display());
    }
    let cipher = Arc::new(cipher);
    let uids = match repo {
        Some(name) => {
            let name = validate::sanitize_path(name)?;
            let uid = storage::settings::resolve_repo_name(backend.as_ref(), &cipher, &name)
                .await?
                .with_context(|| format!("repo '{name}' doesn't exist in this bucket"))?;
            vec![uid]
        }
        None => storage::remote::list_repo_paths(backend.as_ref()).await?,
    };

    let mut damaged = 0usize;
    for uid in &uids {
        let problems = match check(&backend, &cipher, uid, limits).await {
            Ok(problems) => problems,
            // A pack missing from the bucket breaks the ref update of the
            // rebuild itself, which is the same damage fsck would name.
            Err(e) => vec![format!(
                "couldn't rebuild the repo from the bucket: {}",
                without_contents(&e)
            )],
        };
        if problems.is_empty() {
            continue;
        }
        damaged += 1;
        warn!(repo = %uid, "git connectivity check failed:");
        for problem in &problems {
            warn!("  - {problem}");
        }
    }

    if damaged > 0 {
        bail!("{damaged} of {} repo(s) failed the git connectivity check", uids.len());
    }
    info!("gitquarry: git fsck clean -- {} repo(s) checked.", uids.len());
    Ok(())
}

async fn check(backend: &Arc<dyn Backend>, cipher: &Arc<Cipher>, uid: &Uid, limits: &Limits) -> Result<Vec<String>> {
    let remote = Remote::new(
        Arc::clone(backend),
        format!("{}/{uid}", storage::REPOS_PREFIX),
        Arc::clone(cipher),
    );
    let tmp = match &limits.tmp_dir {
        Some(dir) => tempfile::tempdir_in(dir),
        None => tempfile::tempdir(),
    }
    .context("creating temp directory")?;
    git::init_bare(tmp.path(), mirror::stored_object_format(&remote).await?).await?;
    let refused = mirror::sync_bare_repo_from_s3(&remote, tmp.path()).await?;
    let mut problems = git::fsck_connectivity(tmp.path(), limits.timeout).await?;
    for ref_ in &refused {
        // The rebuilt copy has no such ref, so git's own check didn't look.
        let objects = match git::objects_complete(tmp.path(), &ref_.sha).await? {
            true => "its objects are in the bucket",
            false => "and some of its objects are missing",
        };
        problems.push(format!(
            "git refuses to write {} at {}, so no clone gets it; {objects}",
            ref_.name, ref_.sha
        ));
    }
    Ok(problems)
}
