//! Unix permission bits of the files config and secrets are read from.

use std::fs::File;
use std::io;

pub(crate) const GROUP_OTHER_WRITE: u32 = 0o022;
pub(crate) const GROUP_OTHER_READ: u32 = 0o044;
pub(crate) const GROUP_OTHER_ANY: u32 = 0o077;

/// Permission bits of the open `file`: taken from the handle rather than the
/// path, so they belong to the file that is then read (a symlink's target,
/// not the link) and can't change in between.
pub(crate) fn mode(file: &File) -> io::Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    Ok(file.metadata()?.permissions().mode() & 0o7777)
}
