//! Lock files left by a git that was killed (a timeout, the OOM killer, the
//! whole server going down). Git never removes another process's lock, so one
//! of these fails every later write of the same ref or file.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;

/// How long a lock file goes unwritten before it counts as abandoned. A git
/// outlives the request that started it when the client leaves, so a younger
/// one may still have its owner, which holds it for well under this.
const ABANDONED_AFTER: Duration = Duration::from_secs(10);

/// Removes the abandoned lock files of `git_dir` and its refs, waiting for the
/// ones that may still have an owner. Best-effort: one that can't be removed
/// is logged, and git reports it when it gets in the way.
///
/// The caller must hold the mirror's exclusive lock.
pub(crate) async fn clear(git_dir: &Path) {
    let mut locks = Vec::new();
    let mut dirs = vec![git_dir.join("refs")];
    collect(git_dir, &mut locks, None).await;
    while let Some(dir) = dirs.pop() {
        collect(&dir, &mut locks, Some(&mut dirs)).await;
    }
    for lock in locks {
        clear_one(&lock).await;
    }
}

/// [`clear`] for a single lock file, which needn't exist.
pub(super) async fn clear_one(lock: &Path) {
    let asked = Instant::now();
    loop {
        let Ok(meta) = tokio::fs::metadata(lock).await else {
            return;
        };
        let unwritten = meta.modified().ok().and_then(|at| at.elapsed().ok());
        // The wait counts as well, for an mtime that the clock moved past.
        if unwritten.is_some_and(|age| age >= ABANDONED_AFTER) || asked.elapsed() >= ABANDONED_AFTER {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    match tokio::fs::remove_file(lock).await {
        Ok(()) => tracing::warn!(path = %lock.display(), "removed a lock file whose git was killed"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(path = %lock.display(), error = %e, "couldn't remove an abandoned git lock file"),
    }
}

async fn collect(dir: &Path, locks: &mut Vec<PathBuf>, mut subdirs: Option<&mut Vec<PathBuf>>) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
            if let Some(subdirs) = subdirs.as_mut() {
                subdirs.push(path);
            }
        } else if path.extension() == Some(OsStr::new("lock")) {
            locks.push(path);
        }
    }
}
