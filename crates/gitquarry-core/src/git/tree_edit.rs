//! A new tree from a commit's tree and a list of file changes, built in a
//! bare mirror with no working tree: the blobs go in with `hash-object`,
//! the edits through a throwaway index (`GIT_INDEX_FILE`), and the tree
//! comes out of `write-tree`. Every object lands loose in the repo it is
//! given, which for a client's request is a [`quarantine`], not the mirror.

use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// One entry of a tree, as `git ls-tree` lists it.
#[derive(Debug)]
pub struct Entry {
    /// `100644`, `100755`, `120000` (a symlink), `040000` or `160000` (a
    /// submodule).
    pub mode: String,
    pub sha: String,
}

impl Entry {
    pub fn is_tree(&self) -> bool {
        self.mode == "040000"
    }

    /// A regular or executable file; not a symlink or a submodule.
    pub fn is_file(&self) -> bool {
        matches!(self.mode.as_str(), "100644" | "100755")
    }
}

/// One change to a tree, applied by [`edit_tree`].
#[derive(Debug)]
pub enum Edit {
    /// `path` becomes the blob `sha` with `mode`.
    Put {
        path: String,
        mode: &'static str,
        sha: String,
    },
    Remove {
        path: String,
    },
}

/// [`edit_tree`]'s error when git won't apply the edits to the index: a
/// path it refuses, or a file and a directory at one path.
#[derive(Debug)]
pub struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// `git <args>` in `git_dir`, with `index` as its index file and `stdin`
/// written to it.
async fn git(git_dir: &Path, index: Option<&Path>, args: &[&OsStr], stdin: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut cmd = Command::from(gitquarry_config::child_command("git"));
    cmd.env("GIT_DIR", git_dir)
        // A path is matched byte for byte, never as a glob.
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(args)
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    let describe = || {
        args.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut child = cmd
        .spawn()
        .with_context(|| format!("couldn't run git {}", describe()))?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(bytes).await.context("writing to git's stdin")?;
    }
    let out = child.wait_with_output().await.context("waiting for git")?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            describe(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// A throwaway bare repo inside `git_dir` that reads `git_dir`'s objects
/// through `objects/info/alternates` and keeps every object written to it
/// to itself, as receive-pack's quarantine does for a push: what a refused
/// request or a dry run built goes away with it, so a client can't fill the
/// mirror's disk with objects nothing will reference. It has no refs; any
/// git command run in it must name its revisions by sha. Deleted on drop.
pub async fn quarantine(git_dir: &Path) -> Result<tempfile::TempDir> {
    let dir = super::scratch_dir(git_dir)?;
    let root = dir.path();
    let info = root.join("objects").join("info");
    tokio::fs::create_dir_all(&info)
        .await
        .with_context(|| format!("creating {}", info.display()))?;
    tokio::fs::create_dir(root.join("refs"))
        .await
        .context("creating the quarantine's refs")?;
    // Relative to the quarantine's own objects directory, which is where git
    // resolves an alternate from.
    tokio::fs::write(info.join("alternates"), "../../objects\n")
        .await
        .context("writing the quarantine's alternates")?;
    tokio::fs::write(root.join("HEAD"), "ref: refs/heads/main\n")
        .await
        .context("writing the quarantine's HEAD")?;
    // The mirror's config carries its object format; without it a sha256
    // mirror's objects would be unreadable from here.
    tokio::fs::copy(git_dir.join("config"), root.join("config"))
        .await
        .context("copying the mirror's config into the quarantine")?;
    Ok(dir)
}

/// The entries of `commit`'s tree at each of `paths` that exists, by path,
/// along with every tree on the way to them. `paths` are full paths from
/// the root, already validated.
pub async fn entries(git_dir: &Path, commit: &str, paths: &[&str]) -> Result<HashMap<String, Entry>> {
    if paths.is_empty() {
        return Ok(HashMap::new());
    }
    // `-t` lists the trees it walks through to reach a path, and lists a
    // path that is a tree as itself rather than as its contents.
    let mut args: Vec<&OsStr> = ["ls-tree", "-t", "-z", "--full-tree", "--end-of-options", commit, "--"]
        .into_iter()
        .map(OsStr::new)
        .collect();
    args.extend(paths.iter().map(OsStr::new));
    let out = git(git_dir, None, &args, None).await?;
    let mut found = HashMap::new();
    for record in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let record = String::from_utf8_lossy(record);
        let Some((meta, path)) = record.split_once('\t') else {
            bail!("unexpected git ls-tree output: {record}");
        };
        let mut fields = meta.split(' ');
        let (Some(mode), Some(_kind), Some(sha)) = (fields.next(), fields.next(), fields.next()) else {
            bail!("unexpected git ls-tree output: {record}");
        };
        found.insert(
            path.to_string(),
            Entry {
                mode: mode.to_string(),
                sha: sha.to_string(),
            },
        );
    }
    Ok(found)
}

/// Writes `content` as a blob, byte for byte: no attribute or line-ending
/// filter applies.
pub async fn write_blob(git_dir: &Path, content: &[u8]) -> Result<String> {
    let args = ["hash-object", "-w", "-t", "blob", "--no-filters", "--stdin"].map(OsStr::new);
    let out = git(git_dir, None, &args, Some(content)).await?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

/// The tree of `base` (a commit) with `edits` applied, written and
/// returned by sha.
///
/// # Errors
///
/// [`Refused`] when git refuses an edit: a path it won't put in a tree
/// (`.git` in any spelling an NTFS or HFS+ checkout would fold to it), or
/// one that would be a file and a directory at once. Anything else when git
/// fails to run.
pub async fn edit_tree(git_dir: &Path, base: &str, edits: &[Edit]) -> Result<String> {
    let scratch = super::scratch_dir(git_dir)?;
    let index = scratch.path().join("index");
    let index = Some(index.as_path());
    git(
        git_dir,
        index,
        &["read-tree", "--end-of-options", base].map(OsStr::new),
        None,
    )
    .await?;
    let zero = "0".repeat(base.len());
    let mut info = Vec::new();
    for edit in edits {
        let (mode, sha, path) = match edit {
            Edit::Put { path, mode, sha } => (*mode, sha.as_str(), path.as_str()),
            Edit::Remove { path } => ("0", zero.as_str(), path.as_str()),
        };
        info.extend_from_slice(format!("{mode} {sha}\t{path}").as_bytes());
        info.push(0);
    }
    // Both guards on whatever git's own default is, since a commit made here
    // is checked out on every client's filesystem.
    let args = [
        "-c",
        "core.protectNTFS=true",
        "-c",
        "core.protectHFS=true",
        "update-index",
        "-z",
        "--index-info",
    ]
    .map(OsStr::new);
    git(git_dir, index, &args, Some(&info))
        .await
        .map_err(|e| anyhow::Error::new(Refused(e.to_string())))?;
    let out = git(git_dir, index, &[OsStr::new("write-tree")], None).await?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

/// The tree a commit points at.
pub async fn commit_tree_sha(git_dir: &Path, commit: &str) -> Result<String> {
    let rev = format!("{commit}^{{tree}}");
    let args = ["rev-parse", "--verify", "--end-of-options", rev.as_str()].map(OsStr::new);
    let out = git(git_dir, None, &args, None).await?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}
