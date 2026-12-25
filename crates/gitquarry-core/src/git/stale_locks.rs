//! Lock files left by a git that was killed (a timeout, the OOM killer, the
//! whole server going down). Git never removes another process's lock, so one
//! of these fails every later write of the same ref or file.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{OwnedRwLockReadGuard, RwLock};
use tokio::time::Instant;

/// How long a lock file goes unwritten before it counts as abandoned. A git
/// outlives the request that started it when the client leaves, so a younger
/// one may still have its owner, which holds it for well under this unless it
/// is one that [`writing`] announced.
const ABANDONED_AFTER: Duration = Duration::from_secs(10);

const POLL: Duration = Duration::from_millis(50);

/// File in a mirror that a git which only checks refs keeps locked (`flock(2)`),
/// so that other processes know of it: the `pre-receive` hook runs one, and
/// outlives a server that was killed.
const CHECKING: &str = ".gitquarry-checking-refs";

/// By mirror, held for reading by each git that [`writing`] announced.
static WRITERS: LazyLock<Mutex<HashMap<PathBuf, Arc<RwLock<()>>>>> = LazyLock::new(Mutex::default);

/// A git of this process that is writing in a mirror, until dropped.
pub(super) struct Writing {
    _writer: OwnedRwLockReadGuard<()>,
}

/// Announces a git that may hold its lock files longer than the age that
/// tells an abandoned one: writing or packing the refs of a mirror with
/// hundreds of thousands takes minutes, without another write to the lock. The
/// caller keeps the result until that git is gone, not until it stops waiting
/// for it.
pub(super) async fn writing(git_dir: &Path) -> Writing {
    Writing {
        _writer: writers_of(git_dir).read_owned().await,
    }
}

fn writers_of(git_dir: &Path) -> Arc<RwLock<()>> {
    let mut writers = WRITERS.lock().unwrap_or_else(PoisonError::into_inner);
    // Whoever holds or waits for one has its `Arc` too.
    writers.retain(|_, writing| Arc::strong_count(writing) > 1);
    Arc::clone(writers.entry(git_dir.to_path_buf()).or_default())
}

/// Announces to every process a git that holds the locks of the refs it checks,
/// waiting for a [`clear`] under way. Whoever has the file open keeps the
/// announcement, so git is handed it: that one ends when git does, even if the
/// process that started it was killed.
///
/// `None`, which is logged, where the file can't be locked: some network
/// filesystems can't, and a push must not fail for it.
pub(super) async fn checking(git_dir: &Path) -> Option<File> {
    lock_checking(git_dir, File::try_lock_shared).await
}

/// Polls, because a blocked `flock(2)` would keep its thread, and the lock once
/// it came, after the caller is gone.
async fn lock_checking(git_dir: &Path, try_lock: fn(&File) -> Result<(), TryLockError>) -> Option<File> {
    let path = git_dir.join(CHECKING);
    let opened = File::options().create(true).truncate(false).write(true).open(&path);
    let error = match opened {
        Ok(file) => loop {
            match try_lock(&file) {
                Ok(()) => return Some(file),
                Err(TryLockError::WouldBlock) => tokio::time::sleep(POLL).await,
                Err(TryLockError::Error(e)) => break e,
            }
        },
        Err(e) => e,
    };
    tracing::warn!(path = %path.display(), %error, "couldn't lock the file that tells whether a push is checking refs");
    None
}

/// Whether a git that [`writing`] or [`checking`] announced is still at work in
/// `git_dir`. For the first, a `false` lasts only while the caller holds the
/// mirror's exclusive lock; a hook that outlived its push can still start one of
/// the second.
pub(crate) fn is_being_written(git_dir: &Path) -> bool {
    writers_of(git_dir).try_write_owned().is_err()
        || File::open(git_dir.join(CHECKING)).is_ok_and(|file| matches!(file.try_lock(), Err(TryLockError::WouldBlock)))
}

/// Removes the abandoned lock files of `git_dir` and its refs, waiting for the
/// ones that may still have an owner, and first for every git that [`writing`]
/// or [`checking`] announced there, however long it takes. Best-effort: one that can't be removed
/// is logged, and git reports it when it gets in the way.
///
/// The caller must hold the mirror's exclusive lock.
pub(crate) async fn clear(git_dir: &Path) {
    drop(writers_of(git_dir).write_owned().await);
    // Kept to the end, since a hook takes no lock of ours before it starts one.
    let _none_checking = lock_checking(git_dir, File::try_lock).await;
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
        tokio::time::sleep(POLL).await;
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
