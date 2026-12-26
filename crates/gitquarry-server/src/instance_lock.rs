//! Local directories a long-running server must own alone. Two servers on
//! one mirrors dir race on `git init`, pack downloads and `update-ref` under
//! locks that only exist in each process (`gitquarry_core::app::Locks`), and
//! either one's eviction sweep deletes a mirror the other is serving. Two on
//! one on-disk s3db cache don't share files, since s3db gives each process a
//! subdirectory, but each fills up to `max_bytes`, so the directory outgrows
//! the limit set for it. During a blue/green handover both colours run at
//! once, so each needs its own directories, and this turns a shared one into
//! a startup error.
//!
//! The lock is `flock(2)` through [`std::fs::File::try_lock`]
//! (<https://doc.rust-lang.org/std/fs/struct.File.html#method.try_lock>):
//! advisory, on the file's inode, released by the kernel when the process
//! exits however it exits. Containers sharing a bind mount or a named volume
//! on one host share the inode and the kernel, so they see each other's
//! lock. A network filesystem gives no such guarantee (Linux emulates
//! `flock` on NFS with byte-range locks that depend on the server's lock
//! service), and nothing here coordinates instances on different hosts.

use anyhow::{Context, Result};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;

/// Inside the mirrors dir, and never deleted: a lock taken on a file that a
/// later process recreates under the same name would be on a different
/// inode, and both would hold "the" lock.
const MIRRORS_LOCK_FILE: &str = ".instance.lock";

/// Held for the life of the server; the lock goes with the file descriptor.
pub(crate) struct InstanceLock {
    _file: File,
}

impl InstanceLock {
    /// Claims `mirrors_root` for this process.
    ///
    /// # Errors
    ///
    /// Another process holds it, or the lock file can't be opened.
    pub(crate) fn mirrors(mirrors_root: &Path) -> Result<Self> {
        Self::try_mirrors(mirrors_root)?.with_context(|| {
            format!(
                "another gitquarry instance is using the mirrors directory {}: use a separate \
                 --mirrors-dir per instance, e.g. one per colour",
                mirrors_root.display()
            )
        })
    }

    /// [`Self::mirrors`], with `Ok(None)` when another process holds it.
    ///
    /// # Errors
    ///
    /// The lock file can't be opened.
    pub(crate) fn try_mirrors(mirrors_root: &Path) -> Result<Option<Self>> {
        Self::acquire(&mirrors_root.join(MIRRORS_LOCK_FILE))
    }

    /// Claims an on-disk s3db cache directory through a sibling `<dir>.lock`
    /// file. s3db gives every process its own subdirectory, each up to the whole
    /// `max_bytes`, so sharing one would multiply the space it takes.
    ///
    /// # Errors
    ///
    /// Another process holds it, `dir` has no final component to name the
    /// lock after, or the lock file can't be opened.
    pub(crate) fn cache(dir: &Path) -> Result<Self> {
        let name = dir
            .file_name()
            .with_context(|| format!("s3db cache directory {} must name a directory", dir.display()))?;
        let mut lock_name = name.to_os_string();
        lock_name.push(".lock");
        Self::acquire(&dir.with_file_name(lock_name))?.with_context(|| {
            format!(
                "another gitquarry instance is using the s3db cache directory {}: give each instance \
                 its own `resilience.cache.backing.dir` (a relative one lands under each instance's \
                 own cache dir, $XDG_CACHE_HOME)",
                dir.display()
            )
        })
    }

    /// `Ok(None)` when another open file description holds the lock.
    fn acquire(path: &Path) -> Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(InstanceLock { _file: file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e).with_context(|| format!("locking {}", path.display())),
        }
    }
}
