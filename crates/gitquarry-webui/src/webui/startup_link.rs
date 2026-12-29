//! Hands the operator a one-time link to an instance nobody can log in to yet:
//! the setup wizard's or [`super::bootstrap`]'s. The link carries a token that
//! is as good as an admin account, and logs get shipped, kept and read by more
//! people than the operator, so by default the log only names a file that holds
//! it.

use anyhow::{Context, Result, ensure};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Set to `1`, both links go to the log instead of a file, for a container
/// whose disk the operator can't read.
pub const PRINT_VAR: &str = "GITQUARRY_PRINT_SETUP_TOKEN";

/// Longer than any link, so a big file is told apart without reading it.
const MAX_LINK_BYTES: u64 = 1024;

pub enum LinkOutput {
    File(PathBuf),
    Log,
}

/// A link in a file only this process's user can read, deleted on drop. A
/// killed process leaves it behind with a dead token, for the next start to
/// replace.
pub struct LinkFile {
    path: PathBuf,
    contents: String,
}

impl LinkFile {
    /// Writes `link` to `path`, replacing only the link a previous process left
    /// there.
    ///
    /// # Errors
    ///
    /// `path` holds anything else, a symlink included, or can't be written.
    pub fn create(path: &Path, link: &str) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        Self::remove_stale(path)?;
        // `create_new` neither follows a symlink nor opens a file put here since
        // the check, and the mode counts from the start.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("creating {}", path.display()))?;
        let contents = format!("{link}\n");
        if let Err(e) = file.write_all(contents.as_bytes()) {
            // Cut short, the next start wouldn't know it for a link.
            let _ = std::fs::remove_file(path);
            return Err(e).with_context(|| format!("writing {}", path.display()));
        }
        Ok(LinkFile {
            path: path.to_path_buf(),
            contents,
        })
    }

    /// Deletes the link a killed process left at `path`, if there is one.
    ///
    /// # Errors
    ///
    /// `path` holds something else, which is left as it is, or can't be read
    /// or deleted.
    pub fn remove_stale(path: &Path) -> Result<()> {
        let found = match std::fs::symlink_metadata(path) {
            Ok(found) => found,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("looking at {}", path.display())),
        };
        let is_link = found.is_file()
            && found.len() <= MAX_LINK_BYTES
            && holds_link(&std::fs::read(path).with_context(|| format!("reading {}", path.display()))?);
        ensure!(
            is_link,
            "{} isn't a startup link this server wrote, so it was left alone: move it away",
            path.display()
        );
        std::fs::remove_file(path).with_context(|| format!("deleting {}", path.display()))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for LinkFile {
    fn drop(&mut self) {
        // Another process may have put its own link there since.
        if std::fs::read(&self.path).is_ok_and(|found| found == self.contents.as_bytes())
            && let Err(error) = std::fs::remove_file(&self.path)
        {
            tracing::warn!(path = %self.path.display(), %error, "couldn't delete the used startup link");
        }
    }
}

fn holds_link(contents: &[u8]) -> bool {
    std::str::from_utf8(contents)
        .ok()
        .and_then(|text| text.strip_suffix('\n')?.strip_prefix("http://")?.split_once("?token="))
        .is_some_and(|(page, token)| {
            (page.ends_with("/_setup") || page.ends_with("/_bootstrap"))
                && !token.is_empty()
                && token.bytes().all(|b| b.is_ascii_hexdigit())
        })
}
