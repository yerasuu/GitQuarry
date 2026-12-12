//! Unix permission bits of the files config and secrets are read from. Other
//! targets have no such bits, so every check built on [`mode`] is skipped
//! there.

use std::fs::File;
use std::io;

pub(crate) const GROUP_OTHER_WRITE: u32 = 0o022;
pub(crate) const GROUP_OTHER_READ: u32 = 0o044;
pub(crate) const GROUP_OTHER_ANY: u32 = 0o077;

/// Permission bits of the open `file`: taken from the handle rather than the
/// path, so they belong to the file that is then read (a symlink's target,
/// not the link) and can't change in between. `None` off unix.
#[cfg(unix)]
pub(crate) fn mode(file: &File) -> io::Result<Option<u32>> {
    use std::os::unix::fs::PermissionsExt;
    Ok(Some(file.metadata()?.permissions().mode() & 0o7777))
}

#[cfg(not(unix))]
pub(crate) fn mode(_file: &File) -> io::Result<Option<u32>> {
    Ok(None)
}
