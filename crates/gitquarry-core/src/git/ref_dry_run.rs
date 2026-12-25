//! Asks git whether it would take a set of ref changes, without making them.

use super::stale_locks;
use anyhow::{Context, Result};
use std::path::Path;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// One ref to move from `old` to `new`; the zero id is a ref that doesn't
/// exist, on either side.
pub(crate) struct RefChange<'a> {
    pub(crate) refname: &'a str,
    pub(crate) old: &'a str,
    pub(crate) new: &'a str,
}

fn is_zero(oid: &str) -> bool {
    oid.bytes().all(|b| b == b'0')
}

/// Prepares `changes` in `git_dir` as one ref transaction and aborts it.
/// Preparing takes every lock and makes every check a commit relies on (the
/// name's format, `old`, that `new` exists and is a commit for a branch,
/// refs nested in one another, a name the filesystem can't hold, the
/// `reference-transaction` hook), so the answer is git's own rather than a
/// copy of its rules. `Some` is why it refuses, fit for the pushing client.
///
/// `objects` is where the new objects are when that isn't `git_dir`; inside
/// a hook git's quarantine variables already say so.
///
/// If the future is dropped, git still ends on its own, since killing it would
/// leave its locks behind, and [`stale_locks::clear`] waits for it, also from
/// another process than this one.
///
/// # Errors
///
/// git can't be run or was killed.
pub(crate) async fn refusal(
    git_dir: &Path,
    objects: Option<&Path>,
    changes: impl IntoIterator<Item = RefChange<'_>>,
) -> Result<Option<String>> {
    let mut script = b"start\0".to_vec();
    for RefChange { refname, old, new } in changes {
        let fields: &[&str] = match (is_zero(old), is_zero(new)) {
            // git only warns about deleting a ref that isn't there.
            (true, true) => continue,
            (false, true) => &["delete ", refname, "\0", old, "\0"],
            (_, false) => &["update ", refname, "\0", new, "\0", old, "\0"],
        };
        for field in fields {
            script.extend_from_slice(field.as_bytes());
        }
    }
    script.extend_from_slice(b"prepare\0abort\0");

    let mut cmd = Command::from(gitquarry_config::child_command("git"));
    cmd.args(["update-ref", "-z", "--stdin"])
        .env("GIT_DIR", git_dir)
        // The reason is matched below and shown to a client.
        .env("LC_ALL", "C")
        // git refuses any ref transaction while this is set. It guards refs
        // against naming objects a refused push throws away; none is written
        // here, and the objects stay visible through the other two variables.
        .env_remove("GIT_QUARANTINE_PATH")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(objects) = objects {
        cmd.env("GIT_OBJECT_DIRECTORY", objects);
    }
    let writing = stale_locks::writing(git_dir).await;
    if let Some(checking) = stale_locks::checking(git_dir).await {
        // As its stdout only because that reaches git without `unsafe`. The few
        // bytes git answers there overwrite those of the last one.
        cmd.stdout(checking);
    }
    let mut child = cmd.spawn().context("couldn't run git update-ref --stdin")?;
    let mut stdin = child.stdin.take().context("update-ref --stdin stdin")?;
    let ended = tokio::spawn(async move {
        // Ignored, because git stops reading at the first change it refuses and
        // its exit status below says so.
        let _ = stdin.write_all(&script).await;
        drop(stdin);
        let out = child.wait_with_output().await;
        drop(writing);
        out
    });
    let out = ended
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e)))
        .context("waiting for git update-ref --stdin")?;
    if out.status.success() {
        return Ok(None);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code().is_none() {
        anyhow::bail!("git update-ref --stdin was killed: {}", stderr.trim());
    }
    tracing::warn!(reason = %stderr.trim(), "git refuses the refs of a push");
    Ok(Some(client_reason(&stderr)))
}

/// git's message without its prefixes and, for a lock it couldn't create,
/// without the rest of it: that part is the lock file's path on the server.
fn client_reason(stderr: &str) -> String {
    let line = stderr
        .lines()
        .find_map(|line| line.strip_prefix("fatal: "))
        .unwrap_or("git refused the refs");
    let line = line.strip_prefix("prepare: ").unwrap_or(line);
    match line.split_once(": Unable to create '") {
        Some((what, path)) if path.contains("File name too long") => format!("{what}: the name is too long"),
        Some((what, _)) => format!("{what}: it is locked"),
        None => line.to_string(),
    }
}
