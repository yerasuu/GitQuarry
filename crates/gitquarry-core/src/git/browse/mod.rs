//! Read-only git operations for the web UI: tree/blob/log/blame/refs/stats/
//! archive. Kept separate from [`super`] because none of this is needed by
//! the git:// / ssh:// transports or the pre-receive hook — it only exists
//! to render pages. Split by concern (one file per browsing feature) rather
//! than kept as a single module: each submodule re-exports its public items
//! here so every existing `browse::xxx` call site keeps working unchanged.

mod archive;
mod blame;
mod blob;
mod diff;
mod grep;
mod last_touched;
mod log;
mod refs;
mod signature;
mod submodules;
mod tree;

pub use archive::*;
pub use blame::*;
pub use blob::*;
pub use diff::*;
pub use grep::*;
pub use last_touched::*;
pub use log::*;
pub use refs::*;
pub use signature::*;
pub use submodules::*;
pub use tree::*;

use anyhow::{Context, Result};
use std::ffi::OsStr;
use std::path::Path;
use tokio::process::Command;

/// Symbolic ref HEAD points to (`refs/heads/main`), or None if the repo is
/// empty / HEAD doesn't point to anything resolvable.
pub async fn resolve_head(git_dir: &Path) -> Result<Option<String>> {
    let out = Command::from(gitquarry_config::child_command("git"))
        .env("GIT_DIR", git_dir)
        .args(["symbolic-ref", "-q", "HEAD"])
        .output()
        .await
        .context("couldn't run git symbolic-ref -q HEAD")?;
    if !out.status.success() {
        return Ok(None);
    }
    let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if head.is_empty() {
        return Ok(None);
    }
    // `symbolic-ref` alone isn't enough: it succeeds even for an unborn
    // branch (HEAD points at `refs/heads/master`, but that ref has no
    // commit yet) — exactly what a bare repo `git init --bare` just
    // created looks like, e.g. right after `/_new`, before the first push.
    // Without this check that unborn ref would be handed to `ls-tree`/`log`
    // downstream as if it named a real commit and fail loudly.
    let verify = Command::from(gitquarry_config::child_command("git"))
        .env("GIT_DIR", git_dir)
        .args(["rev-parse", "--verify", "-q", "--end-of-options", &head])
        .stdout(std::process::Stdio::null())
        .status()
        .await
        .context("couldn't run git rev-parse --verify")?;
    Ok(verify.success().then_some(head))
}

/// Full sha of the commit `rev` points at (tags dereferenced via `^{commit}`),
/// or `None` if `rev` doesn't resolve to anything in this repo — used to
/// verify a web-submitted tag target actually names an existing commit
/// before it's trusted enough to write into the manifest.
pub async fn resolve_commit(git_dir: &Path, rev: &str) -> Result<Option<String>> {
    let spec = format!("{rev}^{{commit}}");
    let out = Command::from(gitquarry_config::child_command("git"))
        .env("GIT_DIR", git_dir)
        .args(["rev-parse", "--verify", "-q", "--end-of-options", &spec])
        .output()
        .await
        .context("couldn't run git rev-parse --verify")?;
    if !out.status.success() {
        return Ok(None);
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok((!sha.is_empty()).then_some(sha))
}

/// What the reader named isn't there: `rev` names nothing in this repo, its
/// tree has nothing at `path`, or what it has isn't what was asked for (a
/// submodule read as a file). Whoever asked followed a stale or mistyped
/// link, which a caller tells apart from a git failure by downcasting to this.
#[derive(Debug)]
pub struct NoSuchPath {
    rev: String,
    /// Empty when it is `rev` that names nothing.
    path: String,
    /// The type git gives the entry that is there instead, if one is.
    found: Option<String>,
}

impl NoSuchPath {
    fn rev(rev: &str) -> Self {
        Self {
            rev: rev.to_string(),
            path: String::new(),
            found: None,
        }
    }

    /// `found` is the type git gives what is at `path`, `None` for nothing.
    fn entry(rev: &str, path: &str, found: Option<&str>) -> Self {
        Self {
            rev: rev.to_string(),
            path: path.to_string(),
            found: found.map(str::to_string),
        }
    }

    /// The root, asked for as anything but a folder. It is shown as `/`, since
    /// an empty path here means that `rev` is what names nothing.
    fn root_folder(rev: &str) -> Self {
        Self::entry(rev, "/", Some("tree"))
    }
}

impl std::fmt::Display for NoSuchPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { rev, path, found } = self;
        let kind = match found.as_deref() {
            _ if path.is_empty() => return write!(f, "'{rev}' is not a branch, tag or commit of this repo"),
            None => return write!(f, "'{path}' doesn't exist at '{rev}'"),
            Some("commit") => "submodule",
            Some("tree") => "folder",
            Some(_) => "file",
        };
        write!(f, "'{path}' is a {kind} at '{rev}'")
    }
}

impl std::error::Error for NoSuchPath {}

/// `error`, from a git command that reads `rev:path` as a `wanted` (`blob` or
/// `tree`), or [`NoSuchPath`] when that names nothing or something else. Asked
/// only after a failure, so a path that is there costs no extra process, and
/// by resolving the name without reading the object, so a damaged one is
/// still reported as the failure it is.
async fn unless_missing(git_dir: &Path, rev: &str, path: &str, wanted: &str, error: anyhow::Error) -> anyhow::Error {
    let found = match resolve_name(git_dir, &format!("{rev}:{path}")).await {
        Ok(None) => None,
        Ok(Some(_)) => match kind_in_tree(git_dir, rev, path).await {
            Some(kind) if kind != wanted => Some(kind),
            _ => return error,
        },
        // git couldn't be asked, so the failure at hand is all there is to say.
        Err(_) => return error,
    };
    NoSuchPath {
        rev: rev.to_string(),
        path: path.to_string(),
        found,
    }
    .into()
}

/// The type of the entry at `path` as its parent tree records it, which for a
/// submodule is all this repo has: its commit is an object of another one.
async fn kind_in_tree(git_dir: &Path, rev: &str, path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let pathspec = format!(":(literal){path}");
    let args = ["ls-tree", "-z", "--end-of-options", rev, "--", &pathspec].map(OsStr::new);
    let out = crate::git::run_text(Some(git_dir), &args).await.ok()?;
    // "<mode> <type> <sha>\t<path>\0"
    out.split_whitespace().nth(1).map(str::to_string)
}

/// `error`, from a git command that reads the history or the tree of `revs`
/// (one revision, or a `..`/`...` range of two), or [`NoSuchPath`] when one of
/// them names nothing. Asked only after a failure, as [`unless_missing`] is.
async fn unless_unknown_rev(git_dir: &Path, revs: &str, error: anyhow::Error) -> anyhow::Error {
    // A revision holds no `..` and starts with no `.` (`validate_rev`, git's
    // own ref names), so what is left of a `...` is its third dot.
    for rev in revs.split("..").map(|rev| rev.trim_start_matches('.')) {
        let missing = match resolve_name(git_dir, rev).await {
            Ok(None) => true,
            // git resolves a full object id to itself without looking for the
            // object. One a ref leads to is not asked about: its absence is
            // damage, not a mistyped link.
            Ok(Some(sha)) => sha.eq_ignore_ascii_case(rev) && !object_exists(git_dir, rev).await,
            // As in `unless_missing`: git couldn't be asked.
            Err(_) => return error,
        };
        if missing {
            return NoSuchPath::rev(rev).into();
        }
    }
    error
}

/// The object id `name` stands for, `None` when git can't resolve it.
async fn resolve_name(git_dir: &Path, name: &str) -> std::io::Result<Option<String>> {
    let out = Command::from(gitquarry_config::child_command("git"))
        .env("GIT_DIR", git_dir)
        .args(["rev-parse", "--verify", "-q", "--end-of-options", name])
        .output()
        .await?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

/// `true` as well when git couldn't be asked, so the caller keeps the failure
/// it already has.
async fn object_exists(git_dir: &Path, sha: &str) -> bool {
    Command::from(gitquarry_config::child_command("git"))
        .env("GIT_DIR", git_dir)
        .args(["cat-file", "-e", "--end-of-options", sha])
        .output()
        .await
        .map_or(true, |out| out.status.success())
}

/// Bytes the repo at `git_dir` holds in its object store, packed and
/// loose, as `git count-objects -v` reports them.
pub async fn object_store_bytes(git_dir: &Path) -> Result<u64> {
    let out = crate::git::run_text(
        Some(git_dir),
        &[std::ffi::OsStr::new("count-objects"), std::ffi::OsStr::new("-v")],
    )
    .await?;
    let kib: u64 = out
        .lines()
        .filter_map(|line| line.split_once(": "))
        .filter(|(key, _)| matches!(*key, "size" | "size-pack"))
        .filter_map(|(_, value)| value.trim().parse::<u64>().ok())
        .sum();
    Ok(kib.saturating_mul(1024))
}
