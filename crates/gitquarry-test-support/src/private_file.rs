//! Config and secret files the way the loader wants them.

use std::path::Path;

/// Writes `contents` to `path` readable and writable by the owner only.
///
/// `gitquarry-config` refuses a file with literal secrets that group or
/// others can write, and the mode a plain `fs::write` leaves depends on the
/// process umask (0664 under `umask 0002`).
pub fn write_private(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(contents.as_ref())
}
