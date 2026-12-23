//! Blob size/content lookup.

use crate::git::{run, run_text};
use anyhow::{Context, Result};
use std::ffi::OsStr;
use std::path::Path;

/// Blob size at `rev:path`, without pulling it into memory. The empty `path`
/// is the root folder.
///
/// # Errors
///
/// [`super::NoSuchPath`] when nothing is there or it is a folder or a
/// submodule, or git failing.
pub async fn blob_size(git_dir: &Path, rev: &str, path: &str) -> Result<u64> {
    if path.is_empty() {
        let folder = super::NoSuchPath::root_folder(rev);
        return Err(super::unless_unknown_rev(git_dir, rev, folder.into()).await);
    }
    // Not `cat-file -s`: it sizes a folder as readily as a file.
    let pathspec = format!(":(literal){path}");
    let args = ["ls-tree", "-l", "-z", "--end-of-options", rev, "--", &pathspec].map(OsStr::new);
    let out = match run_text(Some(git_dir), &args).await {
        Ok(out) => out,
        Err(e) => return Err(super::unless_missing(git_dir, rev, path, "blob", e).await),
    };
    // "<mode> <type> <sha> <size>\t<path>\0", nothing for a path not there.
    let mut fields = out.split_whitespace().skip(1);
    let kind = fields.next();
    if kind != Some("blob") {
        return Err(super::NoSuchPath::entry(rev, path, kind).into());
    }
    fields
        .nth(1)
        .and_then(|size| size.parse().ok())
        .with_context(|| format!("size of {rev}:{path} isn't a number: {out}"))
}

/// `(blob sha, size in bytes)` for `rev:path` — one `ls-tree -l`, the same
/// single round trip [`blob_size`] costs, and the sha is what lets a caller
/// cache anything derived from these bytes: a blob sha *is* the content, so
/// the key can never go stale.
pub async fn blob_id(git_dir: &Path, rev: &str, path: &str) -> Result<(String, u64)> {
    let out = run_text(
        Some(git_dir),
        &[
            OsStr::new("ls-tree"),
            OsStr::new("-l"),
            OsStr::new("--end-of-options"),
            OsStr::new(rev),
            OsStr::new("--"),
            OsStr::new(path),
        ],
    )
    .await?;
    // `<mode> <type> <sha> <size>\t<path>`, and empty output for a path
    // that isn't in this tree — `ls-tree` reports that by saying nothing
    // rather than failing, so it has to be caught here.
    let (meta, _) = out
        .split_once('\t')
        .with_context(|| format!("{rev}:{path} is not in this tree"))?;
    let mut fields = meta.split_whitespace();
    let kind = fields.nth(1).unwrap_or_default();
    if kind != "blob" {
        anyhow::bail!("{rev}:{path} is a {kind}, not a blob");
    }
    let sha = fields.next().unwrap_or_default().to_string();
    let size = fields
        .next()
        .unwrap_or_default()
        .parse()
        .with_context(|| format!("size of {rev}:{path} isn't a number: {meta}"))?;
    Ok((sha, size))
}

/// Raw bytes of a blob at `rev:path`. A symlink is a blob too: its bytes are
/// the target's path.
///
/// # Errors
///
/// [`super::NoSuchPath`] when nothing is there or it is a folder or a
/// submodule, or git failing.
pub async fn read_blob(git_dir: &Path, rev: &str, path: &str) -> Result<Vec<u8>> {
    let spec = format!("{rev}:{path}");
    // Not `cat-file -p`: it prints a folder's listing as readily as a file.
    let args = ["cat-file", "blob", "--end-of-options", &spec].map(OsStr::new);
    match run(Some(git_dir), &args).await {
        Ok(bytes) => Ok(bytes),
        Err(e) => Err(super::unless_missing(git_dir, rev, path, "blob", e).await),
    }
}

/// At most `max_bytes` of the blob `sha`, and whether it was cut short. By
/// sha rather than `rev:path`, so the bytes are those of the object the
/// caller already looked up and sized.
pub async fn read_blob_capped(git_dir: &Path, sha: &str, max_bytes: u64) -> Result<(Vec<u8>, bool)> {
    crate::git::run_truncating(
        Some(git_dir),
        &[
            OsStr::new("cat-file"),
            OsStr::new("blob"),
            OsStr::new("--end-of-options"),
            OsStr::new(sha),
        ],
        max_bytes,
    )
    .await
}
