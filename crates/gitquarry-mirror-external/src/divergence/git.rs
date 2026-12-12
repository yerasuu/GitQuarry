//! The read-only git calls of a divergence workspace, and the parsing of
//! their `-z` output. Every call runs [`isolate`]d with a time bound, against
//! the workspace only, and reads at most the bytes its caller allows.

use crate::git_remote::isolate;
use anyhow::{Context, Result, bail};
use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// Bound on one local git call in the workspace. Every input is already on
/// disk, so this only catches a pathological history (a walk over millions
/// of commits) while the repo's lock is held.
const LOCAL_OP_TIMEOUT: Duration = Duration::from_secs(60);

/// Output larger than any list or single value a caller here reads without
/// its own cap.
pub(super) const SMALL_OUTPUT: u64 = 64 << 10;

/// `(stdout, whether it was cut at max_bytes)`. Cutting kills git, and its
/// exit status is then not read: the bytes already read are what it wrote, in
/// order. `--literal-pathspecs` so that a path argument is never a glob or a
/// pathspec magic word.
pub(super) async fn run_capped(git_dir: &Path, args: &[&OsStr], max_bytes: u64) -> Result<(Vec<u8>, bool)> {
    let mut cmd = Command::from(gitquarry_config::child_command("git"));
    isolate(cmd.as_std_mut())?;
    cmd.env("GIT_DIR", git_dir)
        .arg("--literal-pathspecs")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let what = describe(args);
    tokio::time::timeout(LOCAL_OP_TIMEOUT, read_capped(cmd, &what, max_bytes))
        .await
        .map_err(|_elapsed| anyhow::anyhow!("git {what} timed out after {LOCAL_OP_TIMEOUT:?}"))?
}

async fn read_capped(mut cmd: Command, what: &str, max_bytes: u64) -> Result<(Vec<u8>, bool)> {
    let mut child = cmd.spawn().with_context(|| format!("couldn't run git {what}"))?;
    let mut stdout = child.stdout.take().context("git stdout was not piped")?;
    let cap = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = stdout.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if out.len() + n > cap {
            let room = cap - out.len();
            out.extend_from_slice(&buf[..room]);
            let _ = child.kill().await;
            return Ok((out, true));
        }
        out.extend_from_slice(&buf[..n]);
    }
    let status = child.wait().await?;
    if !status.success() {
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr).await;
        }
        bail!("git {what} failed: {}", stderr.trim());
    }
    Ok((out, false))
}

/// [`run_capped`] for a short answer, refused when it isn't one.
pub(super) async fn run_text(git_dir: &Path, args: &[&OsStr]) -> Result<String> {
    let (out, cut) = run_capped(git_dir, args, SMALL_OUTPUT).await?;
    if cut {
        bail!("git {} answered more than expected", describe(args));
    }
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

fn describe(args: &[&OsStr]) -> String {
    args.iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Creates the workspace: a bare repo in `object_format` that borrows every
/// object of `served` through `objects/info/alternates`, so a fetch into it
/// only transfers what `served` lacks, and nothing written to it lands in
/// `served`.
pub(super) async fn init_workspace(dir: &Path, served: &Path, object_format: &str) -> Result<()> {
    let format = format!("--object-format={object_format}");
    let mut cmd = Command::from(gitquarry_config::child_command("git"));
    isolate(cmd.as_std_mut())?;
    let out = cmd
        .args(["init", "--bare", "--quiet", &format, "--end-of-options"])
        .arg(dir)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("couldn't run git init")?;
    if !out.status.success() {
        bail!("git init failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let objects = std::path::absolute(served.join("objects")).context("resolving the mirror's object store")?;
    let alternates = dir.join("objects").join("info").join("alternates");
    let mut line = objects.into_os_string().into_encoded_bytes();
    line.push(b'\n');
    tokio::fs::write(&alternates, line)
        .await
        .with_context(|| format!("writing {}", alternates.display()))
}

/// One commit as a list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitSummary {
    pub sha: String,
    pub author: String,
    /// Author time, seconds since the Unix epoch.
    pub authored_at: i64,
    /// The first line of the message, as the commit carries it: untrusted
    /// text from whoever wrote the commit, to be escaped wherever it is shown.
    pub subject: String,
}

/// The format [`parse_commits`] reads: with `-z`, git ends each commit with
/// a NUL too, so every field is followed by exactly one. The name and the
/// subject are cut to a number of columns (and padded with spaces to it),
/// so that one commit with a megabyte-long subject can't blow a page's byte
/// bound ([pretty formats](https://git-scm.com/docs/pretty-formats), `%<(N,trunc)`).
pub(super) const COMMIT_FORMAT: &str = "--format=%H%x00%<(100,trunc)%an%x00%at%x00%<(200,trunc)%s";

/// Parses `git log -z` output in [`COMMIT_FORMAT`]. A commit message can
/// hold a NUL of its own, which would shift every field after it; a record
/// whose id isn't one is refused rather than shown misaligned.
pub(super) fn parse_commits(out: &[u8]) -> Result<Vec<CommitSummary>> {
    let fields: Vec<&[u8]> = out.split(|b| *b == 0).collect();
    let mut commits = Vec::with_capacity(fields.len() / 4);
    for record in fields.chunks(4) {
        let [sha, author, at, subject] = record else {
            if record.iter().all(|f| f.is_empty()) {
                break;
            }
            bail!("unreadable commit list");
        };
        let sha = String::from_utf8_lossy(sha).into_owned();
        if gitquarry_core::validate::validate_sha(&sha).is_err() {
            bail!("unreadable commit list");
        }
        commits.push(CommitSummary {
            sha,
            author: String::from_utf8_lossy(author).trim_end().to_string(),
            authored_at: String::from_utf8_lossy(at).parse().unwrap_or(0),
            subject: String::from_utf8_lossy(subject).trim_end().to_string(),
        });
    }
    Ok(commits)
}

/// What a change did to one path, from `--name-status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    /// File type changed (a file became a symlink, or the reverse).
    TypeChanged,
    /// Anything else git reports, such as an unmerged entry.
    Other,
}

/// One changed path of a side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub kind: ChangeKind,
    /// The path exactly as the tree holds it, newlines and leading dashes
    /// included; not valid UTF-8 is shown lossily and can't be asked for.
    pub path: String,
}

/// Parses `git diff-tree -r -z --name-status --no-renames` output: a status
/// then a path, each NUL-terminated. Stops at `max` entries, and reports
/// whether there were more (or the output was cut mid-entry).
pub(super) fn parse_name_status(out: &[u8], cut: bool, max: usize) -> (Vec<ChangedFile>, bool) {
    let mut fields = out.split(|b| *b == 0);
    let mut files = Vec::new();
    while let Some(status) = fields.next() {
        if status.is_empty() {
            break;
        }
        let Some(path) = fields.next() else {
            return (files, true);
        };
        if files.len() == max {
            return (files, true);
        }
        let kind = match status.first() {
            Some(b'A') => ChangeKind::Added,
            Some(b'M') => ChangeKind::Modified,
            Some(b'D') => ChangeKind::Deleted,
            Some(b'T') => ChangeKind::TypeChanged,
            _ => ChangeKind::Other,
        };
        files.push(ChangedFile {
            kind,
            path: String::from_utf8_lossy(path).into_owned(),
        });
    }
    (files, cut)
}

/// The best common ancestor of two commits, `None` for unrelated histories:
/// `git merge-base` then exits 1 with nothing on stdout, which is an answer,
/// not a failure.
pub(super) async fn merge_base(git_dir: &Path, a: &str, b: &str) -> Result<Option<String>> {
    let mut cmd = Command::from(gitquarry_config::child_command("git"));
    isolate(cmd.as_std_mut())?;
    cmd.env("GIT_DIR", git_dir)
        .args(["merge-base", "--end-of-options", a, b])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(LOCAL_OP_TIMEOUT, cmd.output())
        .await
        .map_err(|_elapsed| anyhow::anyhow!("git merge-base timed out after {LOCAL_OP_TIMEOUT:?}"))?
        .context("couldn't run git merge-base")?;
    let base = String::from_utf8_lossy(&out.stdout).trim().to_string();
    match out.status.code() {
        Some(0) => Ok(Some(base)),
        Some(1) if base.is_empty() && out.stderr.is_empty() => Ok(None),
        _ => bail!("git merge-base failed: {}", String::from_utf8_lossy(&out.stderr).trim()),
    }
}

/// How a tag is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagKind {
    /// The ref names its target directly.
    Lightweight,
    /// A tag object with no signature in it.
    Annotated,
    /// A tag object carrying an OpenPGP, SSH or X.509 signature. Only its
    /// presence is read here: nothing verifies it.
    Signed,
}

/// The armour lines git writes after a tag message when it signs one
/// ([gpg-interface.c](https://github.com/git/git/blob/master/gpg-interface.c),
/// `sigtypes`).
const SIGNATURE_STARTS: [&str; 3] = [
    "-----BEGIN PGP SIGNATURE-----",
    "-----BEGIN SSH SIGNATURE-----",
    "-----BEGIN SIGNED MESSAGE-----",
];

/// What one tag object says: what it points at, and the message.
pub(super) struct TagObject {
    pub target: String,
    pub target_type: String,
    pub kind: TagKind,
    pub message: String,
}

/// Parses `git cat-file tag` output (the headers, a blank line, then the
/// message and any signature).
pub(super) fn parse_tag(raw: &str) -> Result<TagObject> {
    let (headers, message) = raw.split_once("\n\n").unwrap_or((raw, ""));
    let header = |name: &str| {
        headers
            .lines()
            .find_map(|l| l.strip_prefix(name).and_then(|v| v.strip_prefix(' ')))
            .map(str::to_string)
    };
    let (Some(target), Some(target_type)) = (header("object"), header("type")) else {
        bail!("unreadable tag object");
    };
    let signed = message.lines().any(|line| SIGNATURE_STARTS.contains(&line.trim_end()));
    Ok(TagObject {
        target,
        target_type,
        kind: if signed { TagKind::Signed } else { TagKind::Annotated },
        message: message.to_string(),
    })
}
