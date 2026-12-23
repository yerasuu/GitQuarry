//! Which LFS objects a repo's history needs. Nothing in the bucket records it:
//! the only trace is the pointer files committed in place of the content
//! (<https://github.com/git-lfs/git-lfs/blob/main/docs/spec.md>).

use super::run;
use crate::validate::validate_lfs_oid;
use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

/// The spec's own bound: a pointer file is smaller than this.
const POINTER_LIMIT: &str = "--filter=blob:limit=1024";

/// The oids named by every pointer file a ref of `git_dir` reaches, old
/// commits included.
///
/// # Errors
///
/// git can't run or fails, which it does when an object a ref reaches is
/// missing.
pub(crate) async fn lfs_pointers(git_dir: &Path) -> Result<BTreeSet<String>> {
    let args = [
        "rev-list",
        "--objects",
        "--all",
        "--no-object-names",
        "--filter=object:type=blob",
        POINTER_LIMIT,
        "--filter-provided-objects",
    ];
    let blobs = run(Some(git_dir), &args.map(OsStr::new)).await?;

    let mut child = Command::from(gitquarry_config::child_command("git"))
        .env("GIT_DIR", git_dir)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("couldn't run git cat-file --batch")?;
    let mut stdin = child.stdin.take().context("git stdin was not piped")?;
    let stdout = child.stdout.take().context("git stdout was not piped")?;
    let feed = async move {
        let written = stdin.write_all(&blobs).await;
        // Dropping closes the pipe: git reads stdin until EOF.
        drop(stdin);
        written.context("writing stdin of git cat-file --batch")
    };
    // Read while feeding: with both pipes full, each side would wait for the other.
    let ((), oids) = tokio::try_join!(feed, read_pointers(BufReader::new(stdout)))?;
    let status = child.wait().await.context("waiting for git cat-file --batch")?;
    if !status.success() {
        bail!("git cat-file --batch failed: {status}");
    }
    Ok(oids)
}

/// Each object comes as `<sha> <type> <size>`, its content and a newline.
async fn read_pointers(mut out: BufReader<tokio::process::ChildStdout>) -> Result<BTreeSet<String>> {
    let mut oids = BTreeSet::new();
    let mut header = String::new();
    let mut body = Vec::new();
    loop {
        header.clear();
        if out.read_line(&mut header).await.context("reading git cat-file")? == 0 {
            return Ok(oids);
        }
        let size: usize = header
            .trim_end()
            .rsplit_once(' ')
            .and_then(|(_, size)| size.parse().ok())
            .with_context(|| format!("git cat-file answered {:?}", header.trim_end()))?;
        body.resize(size + 1, 0);
        out.read_exact(&mut body).await.context("reading git cat-file")?;
        oids.extend(pointer_oid(&body));
    }
}

fn pointer_oid(blob: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(blob).ok()?;
    let mut lines = text.lines();
    if !lines.next()?.starts_with("version https://git-lfs.github.com/spec/") {
        return None;
    }
    let oid = lines.find_map(|line| line.strip_prefix("oid sha256:"))?;
    validate_lfs_oid(oid).is_ok().then(|| oid.to_string())
}
