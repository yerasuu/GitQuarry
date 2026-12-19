//! Startup check that the local directories the server writes to are
//! writable by the user it runs as. s3db opens the write spool lazily, on the
//! first write it has to queue (`WriteSpool::database`), so without this a
//! spool the process can't write fails a push long after a clean start. The
//! usual cause is a volume an image that ran as root wrote, mounted into one
//! that runs as an unprivileged uid.

use anyhow::{Context, Result};
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::path::Path;

/// Creates `dir` if missing and proves this process can create a file in it.
/// `role` names the directory in the error ("spool", "mirrors").
///
/// Checks `dir` itself, not what is already under it: files an earlier owner
/// left there can still be unwritable, which is why the documented fix is a
/// recursive `chown`.
///
/// # Errors
///
/// `dir` can't be created or written; a permission error says how to fix it.
pub(crate) fn require_writable(dir: &Path, role: &str) -> Result<()> {
    let probe = dir.join(format!(".write-probe-{}", std::process::id()));
    let outcome = std::fs::create_dir_all(dir)
        .and_then(|()| OpenOptions::new().write(true).create_new(true).open(&probe))
        .and_then(|_| std::fs::remove_file(&probe));
    match outcome {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => Err(e).with_context(|| {
            format!(
                "the {role} directory {} is not writable by the user this server runs as: make that user \
                 the owner of it and of everything under it. The container image runs as uid 10001; a \
                 volume an earlier image wrote as root needs a one-shot `chown -R 10001:10001` (see the \
                 README, Docker section)",
                dir.display()
            )
        }),
        Err(e) => Err(e).with_context(|| format!("checking that the {role} directory {} is writable", dir.display())),
    }
}
