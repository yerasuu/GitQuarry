//! Everything git-protocol-shaped lives under this module — the two public
//! transports ([`ssh`], [`http`]) plus the plumbing they (and the
//! pre-receive hook) share:
//! - this file: thin wrappers over the `git` binary, protocol-level:
//!   pack/ref plumbing.
//! - [`ssh`]: the embedded `ssh://` server.
//! - [`http`]: git smart-HTTP, layered as middleware onto the web server's
//!   router (see its own module doc for why) — the only piece here that
//!   isn't purely transport-agnostic plumbing, since it has to cooperate
//!   with `gitquarry_webui::webui`'s router instead of owning its own listener.
//!
//! Read-heavy operations for the web UI (log, tree, blame, archive, ...)
//! live in [`browse`] instead — different concern, different consumers:
//! that's browsing-UI support code, not protocol serving.
//!
//! Two rules that apply to the whole module (and `browse`):
//! - git's output is decoded with `from_utf8_lossy`: file names, authors and
//!   commit messages aren't guaranteed to be utf8, and failing the whole
//!   request over one stray byte would be worse than showing a `U+FFFD`.
//! - any rev/path coming from outside goes after `--end-of-options`, so git
//!   doesn't interpret it as a flag even if it starts with `-`.

pub mod browse;
pub mod codeowners;
pub mod http;
mod kill_group;
pub(crate) mod lfs;
mod lfs_pointers;
mod object_format;
mod peer_fetch;
mod peer_watch;
pub mod process_memory;
mod ref_changes;
pub(crate) mod ref_dry_run;
pub mod remote_output;
pub mod signing;
pub mod ssh;
pub(crate) mod stale_locks;
pub(crate) mod tree_edit;

pub use kill_group::KillGroup;
pub use lfs::LfsLimits;
pub(crate) use lfs_pointers::lfs_pointers;
pub use object_format::{ObjectFormat, object_format, remote_object_format};
pub use peer_fetch::{PeerFetchLimits, fetch_remote_url};
pub use ref_changes::RefusedRef;
pub(crate) use ref_changes::apply_ref_changes;

use anyhow::{Context, Result, bail};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// `git`, killed when its caller is gone: a client that leaves or a timeout
/// drops the future, and git would go on for nobody. Not for one that takes lock
/// files in the mirror, see [`run_writer`].
fn git_command() -> Command {
    let mut cmd = Command::from(gitquarry_config::child_command("git"));
    cmd.kill_on_drop(true);
    cmd
}

/// Runs `git <args>` (with `GIT_DIR` if given) and returns raw stdout.
/// Takes an explicit `git_dir` instead of inheriting the environment because
/// the server handles several repos at once in the same process.
async fn run(git_dir: Option<&Path>, args: &[&OsStr]) -> Result<Vec<u8>> {
    let mut cmd = git_command();
    if let Some(dir) = git_dir {
        cmd.env("GIT_DIR", dir);
    }
    cmd.args(args);
    let out = cmd
        .output()
        .await
        .with_context(|| format!("couldn't run git {}", describe(args)))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            describe(args),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// [`run`] with `input` fed to git's stdin. The write runs alongside the
/// read: a command that starts printing before it has read all its input
/// would otherwise fill the stdout pipe while we are still blocked on stdin.
async fn run_with_stdin(git_dir: &Path, args: &[&OsStr], input: &[u8]) -> Result<Vec<u8>> {
    feed(git_dir, args, input, None, None).await
}

/// [`run_with_stdin`] for a git that writes in the mirror at `git_dir`. It
/// outlives a dropped future, and until it ends [`stale_locks::clear`] waits
/// for it and `mirror::gc` keeps the mirror.
async fn run_writer(git_dir: &Path, args: &[&OsStr], input: &[u8]) -> Result<Vec<u8>> {
    let writing = stale_locks::writing(git_dir).await;
    feed(git_dir, args, input, Some(writing), None).await
}

/// Keeps `held` until git is gone, also if the future is dropped before. A git
/// that takes more than `max_memory` bytes or whose future is dropped is killed,
/// but not one with something `held`: killed, it would leave its locks behind.
async fn feed(
    git_dir: &Path,
    args: &[&OsStr],
    input: &[u8],
    held: Option<stale_locks::Writing>,
    max_memory: Option<u64>,
) -> Result<Vec<u8>> {
    let mut child = git_command()
        .env("GIT_DIR", git_dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(held.is_none())
        .spawn()
        .with_context(|| format!("couldn't run git {}", describe(args)))?;
    let pid = child.id();
    let mut stdin = child.stdin.take().context("git stdin was not piped")?;
    let feed = async move {
        let written = stdin.write_all(input).await;
        // Dropping closes the pipe: git reads stdin until EOF.
        drop(stdin);
        written
    };
    let ended = child.wait_with_output();
    let (written, out) = if let Some(held) = held {
        let ended = tokio::spawn(async move {
            let out = ended.await;
            drop(held);
            out
        });
        let (written, out) = tokio::join!(feed, ended);
        (written, out.unwrap_or_else(|e| Err(std::io::Error::other(e))))
    } else if let Some(max) = max_memory {
        tokio::select! {
            ran = async { tokio::join!(feed, ended) } => ran,
            () = process_memory::process_exceeds(pid, max) => bail!(
                "git {} was stopped: it took more than the {max} bytes of memory [mirrors] pack_max_memory_mib allows",
                describe(args)
            ),
        }
    } else {
        tokio::join!(feed, ended)
    };
    let out = out.with_context(|| format!("waiting for git {}", describe(args)))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            describe(args),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    written.with_context(|| format!("writing stdin of git {}", describe(args)))?;
    Ok(out.stdout)
}

/// The stdin of a `--stdin` rev walk (`rev-list --stdin`, `pack-objects
/// --revs`): `new_tips` as they are, each of `have_tips` behind `^`, one
/// per line.
///
/// stdin rather than argv because a push lists every existing tip, and
/// thousands of refs at ~42 bytes each outgrow the OS argument limit.
/// stdin has no `--end-of-options`: git takes a line starting with `-` as
/// an option and one starting with `^` as an exclusion, so every entry
/// must be a full sha.
fn rev_walk_input<'a>(new_tips: impl IntoIterator<Item = &'a str>, have_tips: &[String]) -> Result<Vec<u8>> {
    let mut input = Vec::with_capacity((have_tips.len() + 1) * 66);
    for tip in new_tips {
        crate::validate::validate_sha(tip)?;
        input.extend_from_slice(tip.as_bytes());
        input.push(b'\n');
    }
    for tip in have_tips {
        crate::validate::validate_sha(tip)?;
        input.push(b'^');
        input.extend_from_slice(tip.as_bytes());
        input.push(b'\n');
    }
    Ok(input)
}

/// Same as [`run`] but refuses to buffer more than `max_bytes` of stdout,
/// killing the child the moment it goes over.
///
/// `run` buffers whatever git decides to emit, which is fine for the
/// bounded output every other command here produces (a ref list, a diff, a
/// blob already size-checked by its caller) and wrong for `git archive`,
/// whose output scales with the whole tree. `webui::export::snapshot`
/// reaches that path anonymously and unthrottled, so without a ceiling one
/// request could size its own memory footprint off the biggest public repo
/// on the instance.
///
/// This bounds *one* request; concurrent requests still add up. Streaming
/// the archive straight to the client would remove that too, but not while
/// zip repacking needs the whole tar in hand — see
/// [`crate::git::browse::archive_one`].
pub(crate) async fn run_capped(git_dir: Option<&Path>, args: &[&OsStr], max_bytes: u64) -> Result<Vec<u8>> {
    let (out, truncated) = run_truncating(git_dir, args, max_bytes).await?;
    if truncated {
        bail!("git {} produced more than the {max_bytes}-byte limit", describe(args));
    }
    Ok(out)
}

/// `(stdout, whether it was cut short)` — [`run_capped`]'s reader without
/// its verdict, for a caller that has something better to show than an
/// error when git's output runs long (a commit page that can offer the raw
/// patch instead of rendering a 50MB diff into HTML). Cut short, stdout is
/// exactly its first `max_bytes`, which can end mid-line or mid-character.
///
/// Truncation isn't a failure here, so the killed child's exit status is
/// deliberately not checked in that case: `SIGPIPE`/`SIGKILL` on a producer
/// we stopped on purpose says nothing about whether the bytes already read
/// are good, and they are — git writes a patch in order.
pub(crate) async fn run_truncating(git_dir: Option<&Path>, args: &[&OsStr], max_bytes: u64) -> Result<(Vec<u8>, bool)> {
    run_truncating_accepting(git_dir, args, max_bytes, &[0]).await
}

/// [`run_truncating`] for a command whose exit codes in `success` all mean
/// it ran fine, such as `git grep`'s `1` for "no match".
pub(crate) async fn run_truncating_accepting(
    git_dir: Option<&Path>,
    args: &[&OsStr],
    max_bytes: u64,
    success: &[i32],
) -> Result<(Vec<u8>, bool)> {
    use tokio::io::AsyncReadExt;

    let mut cmd = git_command();
    if let Some(dir) = git_dir {
        cmd.env("GIT_DIR", dir);
    }
    let mut child = cmd
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("couldn't run git {}", describe(args)))?;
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
            out.extend_from_slice(buf.get(..cap - out.len()).unwrap_or_default());
            // Don't finish reading just to throw it away: stop the producer.
            let _ = child.kill().await;
            return Ok((out, true));
        }
        out.extend_from_slice(&buf[..n]);
    }

    let status = child.wait().await?;
    if !status.code().is_some_and(|code| success.contains(&code)) {
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr).await;
        }
        bail!("git {} failed: {}", describe(args), stderr.trim());
    }
    Ok((out, false))
}

/// Same as [`run`] but returns stdout as trimmed text.
async fn run_text(git_dir: Option<&Path>, args: &[&OsStr]) -> Result<String> {
    let out = run(git_dir, args).await?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

fn describe(args: &[&OsStr]) -> String {
    args.iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// What the name of every [`scratch_dir`] starts with.
pub(crate) const SCRATCH_PREFIX: &str = ".gitquarry-tmp-";

/// Temp dir for building packs, created INSIDE `git_dir` (not the system
/// /tmp): `git pack-objects` writes its temp file and renames it to the
/// final destination, and that rename fails with "Invalid cross-device
/// link" if the destination is on a different filesystem than
/// `.git/objects` (typical when /tmp is tmpfs and the repo is on a regular
/// disk).
pub fn scratch_dir(git_dir: &Path) -> Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(SCRATCH_PREFIX)
        .tempdir_in(git_dir)
        .with_context(|| format!("creating temp dir in {}", git_dir.display()))
}

/// true if `ancestor` is an ancestor (or equal to) `descendant`, both
/// resolved against `git_dir` — unlike every other object/rev this module
/// looks up, `ancestor`/`descendant` here can come from two different
/// repos' own idea of a ref's sha (`mirror::external::plan_ref_sync`'s
/// local-vs-remote comparison), so both must already be present as real
/// objects in `git_dir` (the caller's job, e.g. via a fetch) before this is
/// called — this only asks whether the connection between them exists, not
/// how to make it exist.
pub async fn is_ancestor(git_dir: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let status = git_command()
        .current_dir(git_dir)
        .args(["merge-base", "--is-ancestor", "--end-of-options"])
        .args([ancestor, descendant])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .context("couldn't run git merge-base")?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!("git merge-base --is-ancestor exited with unexpected status: {status:?}"),
    }
}

/// The best common ancestor of two commits in `git_dir`, the one
/// `git diff a...b` starts from; `None` when their histories never met.
///
/// # Errors
///
/// Either commit is missing, or git can't be run.
pub async fn merge_base(git_dir: &Path, a: &str, b: &str) -> Result<Option<String>> {
    let out = git_command()
        .current_dir(git_dir)
        .args(["merge-base", "--end-of-options", a, b])
        .output()
        .await
        .context("couldn't run git merge-base")?;
    match out.status.code() {
        Some(0) => Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_string())),
        Some(1) => Ok(None),
        _ => bail!("git merge-base failed: {}", String::from_utf8_lossy(&out.stderr).trim()),
    }
}

/// Whether `sha` and every object it reaches are in `git_dir`, which is
/// what a ref recreated at `sha` needs to be served at all. Only the part
/// no ref of `git_dir` already reaches is walked (`--not --all`): that part
/// exists whenever the repo is sound, and the walk stays as long as the
/// history only `sha` reaches.
///
/// `Ok(false)` for any refusal by git (a missing object, a sha that names
/// nothing); `Err` only when git can't be run.
pub async fn objects_complete(git_dir: &Path, sha: &str) -> Result<bool> {
    let status = git_command()
        .env("GIT_DIR", git_dir)
        .args([
            "rev-list",
            "--objects",
            "--quiet",
            "--missing=error",
            "--not",
            "--all",
            "--not",
            "--end-of-options",
            sha,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .context("couldn't run git rev-list")?;
    Ok(status.success())
}

/// Copies the objects of `src_ref` from the local bare repo at `src_git_dir`
/// into `dest_git_dir` and returns the commit it points at — a cross-fork
/// merge request's target mirror pulling in the fork's objects, without the
/// two repos sharing any storage (see `domain::merge_request`'s own doc comment: forks are fully
/// independent S3 prefixes and bare mirrors, there's no other path for one
/// mirror to see another's objects). Already-present objects are skipped, so
/// repeating it is cheap.
///
/// Writes no ref nor `FETCH_HEAD`: callers may hold the lock of `dest_git_dir`
/// shared, which allows neither, and a ref left behind would refuse the next
/// fetch after a force push. The caller must hold the lock of `src_git_dir`
/// too, or the commit returned may not be the one fetched.
///
/// `src_git_dir` is always a server-built path (`mirrors_root.join(uid)`),
/// never client-controlled text; `src_ref` is the full name of a branch the
/// caller already ran through `validate::validate_rev` (no `:` in its accepted
/// charset, so it can't be read as a refspec with a destination).
///
/// # Errors
///
/// `src_ref` doesn't exist, or git fails.
pub async fn fetch_local(dest_git_dir: &Path, src_git_dir: &Path, src_ref: &str) -> Result<String> {
    let sha = browse::resolve_commit(src_git_dir, src_ref)
        .await?
        .with_context(|| format!("{src_ref} doesn't exist in {}", src_git_dir.display()))?;
    run_writer(
        dest_git_dir,
        &[
            OsStr::new("fetch"),
            OsStr::new("--no-tags"),
            OsStr::new("--no-write-fetch-head"),
            OsStr::new("--end-of-options"),
            src_git_dir.as_os_str(),
            OsStr::new(src_ref),
        ],
        b"",
    )
    .await?;
    Ok(sha)
}

#[derive(Debug, PartialEq, Eq)]
pub enum MergeTreeOutcome {
    /// A clean 3-way merge — the resulting tree's sha, ready for
    /// [`commit_tree`].
    Clean(String),
    /// Conflicting paths, deduplicated and sorted. Nothing was written to
    /// disk beyond `git`'s own internal scratch objects — same as a real
    /// `git merge` leaves nothing committed on conflict.
    Conflicted(Vec<String>),
}

/// Real 3-way merge of `ours`/`theirs` without touching a working tree or
/// the index — `git merge-tree --write-tree`, added in git 2.38. Exit code
/// `1` means conflicts, not a failure: unlike [`run`], this doesn't `bail!`
/// on it, since the caller needs the actual conflicted paths back, not just
/// an error string.
///
/// `merge_base` overrides which commit git treats as the common ancestor
/// (`--merge-base=<commit>`, added in git 2.40) instead of letting git find
/// one itself. A real merge of two branches wants `None` (git's own
/// merge-base search is exactly what a real `git merge` would do); replaying
/// one commit onto a new parent — [`crate::domain::merge_request::merge()`]'s rebase
/// strategy — wants `Some(that commit's own first parent)`, which is what
/// turns this 3-way merge into cherry-pick semantics (apply just that
/// commit's own diff, not everything back to whatever git would've picked
/// as the merge base on its own).
///
/// Conflict output shape (verified against git 2.55): stdout is the
/// (partial, conflict-marker-containing) tree oid on line 1, then one line
/// per conflicted stage — `<mode> <blob-sha> <stage>\t<path>` (stage 1/2/3 =
/// base/ours/theirs, so one path can appear on 2-3 lines) — up to a blank
/// line, followed by human-readable "Auto-merging"/"CONFLICT" messages this
/// only needs the paths out of, not the prose.
pub async fn merge_tree(
    git_dir: &Path,
    ours: &str,
    theirs: &str,
    merge_base: Option<&str>,
) -> Result<MergeTreeOutcome> {
    let mut args = vec!["merge-tree".to_string(), "--write-tree".to_string()];
    if let Some(base) = merge_base {
        args.push(format!("--merge-base={base}"));
    }
    args.push("--end-of-options".to_string());
    args.push(ours.to_string());
    args.push(theirs.to_string());
    let out = git_command()
        .env("GIT_DIR", git_dir)
        .args(&args)
        .output()
        .await
        .context("couldn't run git merge-tree")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines();
    match out.status.code() {
        Some(0) => {
            let tree = lines.next().unwrap_or("").trim().to_string();
            if tree.is_empty() {
                bail!("git merge-tree returned no tree sha");
            }
            Ok(MergeTreeOutcome::Clean(tree))
        }
        Some(1) => {
            lines.next(); // the (conflict-marker) tree oid — not useful here
            let mut paths = std::collections::BTreeSet::new();
            for line in lines {
                if line.is_empty() {
                    break; // end of the stage-entry block
                }
                if let Some((_, path)) = line.split_once('\t') {
                    paths.insert(path.to_string());
                }
            }
            Ok(MergeTreeOutcome::Conflicted(paths.into_iter().collect()))
        }
        _ => bail!(
            "git merge-tree exited with unexpected status {:?}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

/// Writes a new commit object with `tree` and `parents`, returning its sha —
/// the plumbing a server-side merge builds its merge/squash/rebased commit
/// with, since there's no working tree/index to run a real `git
/// merge`/`git commit` against a bare mirror. `tree`/`parents` are shas
/// this code already computed/read (trusted); `message` reaches `-m` as a
/// single argv value, so a leading `-` (from an MR title) can't be parsed as
/// a flag — verified directly against git 2.55.
///
/// `author`/`committer` are each `(name, email, date)`, set via
/// `GIT_AUTHOR_*`/`GIT_COMMITTER_*` env vars rather than a commit-tree flag
/// (there isn't one) — both always explicit, never left to fall back to
/// this process's own `git config`, which a bare deploy container has no
/// reason to carry. Real `git rebase` keeps each replayed commit's original
/// author/date and only updates the committer to whoever's rebasing; a
/// regular merge or squash commit instead sets both to whoever's merging,
/// same as today.
pub async fn commit_tree(
    git_dir: &Path,
    tree: &str,
    parents: &[&str],
    message: &str,
    author: (&str, &str, &str),
    committer: (&str, &str, &str),
    signing_key: Option<&Path>,
) -> Result<String> {
    // `-c` before the subcommand, not repo config: the mirror is a
    // disposable cache (`mirror::gc` evicts it), so anything written into
    // its own config would have to be re-established on every re-clone.
    // These three only ever apply to this one invocation.
    // `-c name=value` is one argument, not two: split across a pair, git
    // reads the path as the subcommand and reports it as an unknown one.
    // `user.signingkey` takes the *path* to the private key for SSH
    // signing; git shells out to `ssh-keygen -Y sign` with it.
    let signing_setting = signing_key.map(|p| {
        let mut arg = std::ffi::OsString::from("user.signingkey=");
        arg.push(p);
        arg
    });
    let mut args: Vec<&OsStr> = Vec::new();
    if let Some(setting) = signing_setting.as_ref() {
        args.push(OsStr::new("-c"));
        args.push(OsStr::new("gpg.format=ssh"));
        args.push(OsStr::new("-c"));
        args.push(setting);
    }
    args.push(OsStr::new("commit-tree"));
    if signing_setting.is_some() {
        args.push(OsStr::new("-S"));
    }
    args.push(OsStr::new(tree));
    for parent in parents {
        args.push(OsStr::new("-p"));
        args.push(OsStr::new(parent));
    }
    args.push(OsStr::new("-m"));
    args.push(OsStr::new(message));
    let mut cmd = git_command();
    cmd.env("GIT_DIR", git_dir)
        .args(&args)
        .env("GIT_AUTHOR_NAME", author.0)
        .env("GIT_AUTHOR_EMAIL", author.1)
        .env("GIT_AUTHOR_DATE", author.2)
        .env("GIT_COMMITTER_NAME", committer.0)
        .env("GIT_COMMITTER_EMAIL", committer.1)
        .env("GIT_COMMITTER_DATE", committer.2);
    let out = cmd.output().await.context("couldn't run git commit-tree")?;
    if !out.status.success() {
        bail!(
            "git commit-tree failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// One source-branch commit as [`crate::domain::merge_request::merge()`]'s rebase
/// strategy needs to replay it onto a new parent: enough to call
/// [`merge_tree`] with `parent` as the explicit merge-base (cherry-pick
/// semantics) and then [`commit_tree`] with the original author preserved.
///
/// `parent` is `None` for a root commit (no parent to diff against) — the
/// rebase strategy bails on that rather than guessing a merge base, same as
/// it bails on an actual merge commit ([`parents`] holding more than one
/// sha): both are edge cases a linear MR branch doesn't hit in practice, and
/// guessing wrong would silently replay the wrong diff.
///
/// [`parents`]: RebaseCommit::parents
pub struct RebaseCommit {
    pub parents: Vec<String>,
    pub author_name: String,
    pub author_email: String,
    pub author_date: String,
    pub message: String,
}

/// Count of commits in `range` (e.g. `"old..new"`, or just `"new"` for a
/// branch that didn't exist before) — `--count` has git report just the
/// number without ever materializing the sha list, unlike
/// [`rev_list_range`], so this stays cheap even for a huge initial import.
pub async fn rev_list_count(git_dir: &Path, range: &str) -> Result<u64> {
    let out = run_text(
        Some(git_dir),
        &[
            OsStr::new("rev-list"),
            OsStr::new("--count"),
            OsStr::new("--end-of-options"),
            OsStr::new(range),
        ],
    )
    .await?;
    out.trim()
        .parse::<u64>()
        .context("git rev-list --count returned non-numeric output")
}

/// Oldest-first shas in `range` (e.g. `"base..head"`) — the replay order a
/// rebase needs, opposite of `git log`'s default newest-first.
pub async fn rev_list_range(git_dir: &Path, range: &str) -> Result<Vec<String>> {
    let out = run_text(
        Some(git_dir),
        &[
            OsStr::new("rev-list"),
            OsStr::new("--reverse"),
            OsStr::new("--end-of-options"),
            OsStr::new(range),
        ],
    )
    .await?;
    Ok(out.lines().map(str::to_string).filter(|l| !l.is_empty()).collect())
}

/// Field separator matching [`browse::log::LOG_SEP`] — a unit separator
/// can't appear in an author name, and `%B` (the raw, possibly-multiline
/// body) is last so a stray newline in it can't be mistaken for a field
/// boundary.
const REBASE_SEP: &str = "\x1f";

pub async fn commit_detail_for_rebase(git_dir: &Path, sha: &str) -> Result<RebaseCommit> {
    let out = run_text(
        Some(git_dir),
        &[
            OsStr::new("log"),
            OsStr::new("-1"),
            OsStr::new("--format=%P\x1f%an\x1f%ae\x1f%aI\x1f%B"),
            OsStr::new("--end-of-options"),
            OsStr::new(sha),
        ],
    )
    .await?;
    let mut parts = out.splitn(5, REBASE_SEP);
    let parents = parts
        .next()
        .unwrap_or("")
        .split_whitespace()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let author_name = parts.next().unwrap_or("").to_string();
    let author_email = parts.next().unwrap_or("").to_string();
    let author_date = parts.next().unwrap_or("").to_string();
    let message = parts.next().unwrap_or("").trim().to_string();
    Ok(RebaseCommit {
        parents,
        author_name,
        author_email,
        author_date,
        message,
    })
}

#[derive(Debug)]
pub struct PackFiles {
    /// Name to upload the pack under, a [`unique_pack_name`]; the local
    /// files keep the name git gave them.
    pub base_name: String,
    pub pack_path: PathBuf,
    pub idx_path: PathBuf,
}

/// Packs the objects reachable from `new_sha` that aren't reachable from any
/// of `have_tips`. Returns None if there are no new objects to send.
///
/// `git_dir` is explicit rather than relying on an ambient `GIT_DIR` (unlike
/// most reads in this module, which take an `Option<&Path>` because a
/// missing one just means "use the environment"): this function's original
/// caller, the pre-receive hook (`mirror::hook`), only ever runs as a real
/// git hook, which git itself invokes with `GIT_DIR` already set in the
/// process environment — but `domain::merge_request::merge`'s server-side
/// merge is a second caller that has no such ambient `GIT_DIR` (the main
/// process juggles many repos, never sets one process-wide), so both the
/// `rev-list` and `pack-objects` subprocesses below need it passed in
/// directly.
pub async fn pack_objects_for_push(
    git_dir: &Path,
    new_sha: &str,
    have_tips: &[String],
    out_dir: &Path,
) -> Result<Option<PackFiles>> {
    pack_objects_for_tips(git_dir, [new_sha], have_tips, out_dir, None).await
}

/// [`pack_objects_for_push`] for several new tips at once: one pack holding
/// every object reachable from any of `new_tips` and from none of
/// `have_tips`, so a push of many refs costs one walk and one upload.
/// Returns None when that set is empty, never an empty pack.
///
/// # Errors
///
/// Any tip that isn't a full hex sha is refused before git runs (see
/// [`rev_walk_input`]), as is a tip missing from `git_dir`. A git that takes more
/// than `max_memory` bytes is stopped, where the system has a `/proc` to watch it.
pub async fn pack_objects_for_tips<'a>(
    git_dir: &Path,
    new_tips: impl IntoIterator<Item = &'a str>,
    have_tips: &[String],
    out_dir: &Path,
    max_memory: Option<u64>,
) -> Result<Option<PackFiles>> {
    let input = rev_walk_input(new_tips, have_tips)?;
    let prefix = out_dir.join("pack");
    // `--revs` walks inside pack-objects itself, so the object list is
    // never buffered here the way a separate `rev-list --objects` is.
    let args = [OsStr::new("pack-objects"), OsStr::new("--revs"), prefix.as_os_str()];
    let out = feed(git_dir, &args, &input, None, max_memory).await?;
    written_pack(out_dir, &out).await
}

/// [`pack_files`] of a `pack-objects` that walked the history itself, None when
/// the walk found nothing.
async fn written_pack(out_dir: &Path, stdout: &[u8]) -> Result<Option<PackFiles>> {
    let pack = pack_files(out_dir, stdout)?;
    if pack_object_count(&pack.pack_path).await? == 0 {
        // pack-objects writes a header-only pack for an empty walk. Removed
        // so nothing reusing `out_dir` takes it for a real one; the `.rev`
        // is there when `pack.writeReverseIndex` is on (git's default).
        let _ = tokio::fs::remove_file(&pack.pack_path).await;
        let _ = tokio::fs::remove_file(&pack.idx_path).await;
        let _ = tokio::fs::remove_file(pack.pack_path.with_extension("rev")).await;
        return Ok(None);
    }
    Ok(Some(pack))
}

/// One pack of exactly the objects `ids` names, and of nothing they reach.
/// Returns None when there are none.
///
/// # Errors
///
/// As [`pack_objects_for_tips`], `max_memory` included.
pub async fn pack_exactly(
    git_dir: &Path,
    ids: impl IntoIterator<Item = String>,
    out_dir: &Path,
    max_memory: Option<u64>,
) -> Result<Option<PackFiles>> {
    let mut input = Vec::new();
    for id in ids {
        // On stdin git takes `-<sha>` as an object to leave out.
        crate::validate::validate_sha(&id)?;
        input.extend_from_slice(id.as_bytes());
        input.push(b'\n');
    }
    if input.is_empty() {
        return Ok(None);
    }
    let prefix = out_dir.join("pack");
    let args = [OsStr::new("pack-objects"), prefix.as_os_str()];
    let out = feed(git_dir, &args, &input, None, max_memory).await?;
    pack_files(out_dir, &out).map(Some)
}

/// Object count from a pack's 12-byte header (`PACK`, version, count, all
/// big-endian; gitformat-pack(5)).
async fn pack_object_count(pack_path: &Path) -> Result<u32> {
    use tokio::io::AsyncReadExt;

    let mut header = [0u8; 12];
    tokio::fs::File::open(pack_path)
        .await
        .with_context(|| format!("opening {}", pack_path.display()))?
        .read_exact(&mut header)
        .await
        .with_context(|| format!("reading the header of {}", pack_path.display()))?;
    let (magic, rest) = header.split_at(4);
    if magic != b"PACK" {
        bail!("{} is not a git pack", pack_path.display());
    }
    let count: [u8; 4] = rest[4..8].try_into().context("pack header count")?;
    Ok(u32::from_be_bytes(count))
}

/// Keeps what [`pack_all_objects`] needs for the files of an ordinary repo well
/// under a gigabyte: by default git looks for deltas with a thread per
/// processor, each holding ten files of up to 512 MiB. Deltas the packs already
/// have are kept whatever the size of the file.
const PACK_ALL_ARGS: [&str; 6] = [
    "-c",
    "pack.threads=4",
    "-c",
    "pack.windowMemory=64m",
    "-c",
    "core.bigFileThreshold=32m",
];

/// Packs every object reachable from any ref — federation layer 2's
/// fork-from-peer seed (`domain::remote_fork`): unlike
/// [`pack_objects_for_push`] (one new tip, excluding what the other side
/// already has), a freshly forked destination bucket has nothing yet, so this
/// needs everything the synced peer mirror has, not just one branch's history.
/// Returns None when there is nothing, never an empty pack.
///
/// The peer chose those objects, so git gets at most `max_memory` bytes, as a
/// limit of the process like [`fetch_remote_url`]'s, and it walks the history
/// itself: a list of the objects would be held here, where nothing limits it.
///
/// # Errors
///
/// git fails, which it also does when it needs more memory than that.
pub async fn pack_all_objects(git_dir: &Path, out_dir: &Path, max_memory: u64) -> Result<Option<PackFiles>> {
    let out = Command::from(gitquarry_config::child_command("sh"))
        .env("GIT_DIR", git_dir)
        .args(["-c", "ulimit -d \"$1\" || exit 125; shift; exec git \"$@\"", "sh"])
        .arg(max_memory.div_ceil(1024).to_string())
        .args(PACK_ALL_ARGS)
        .args(["pack-objects", "--quiet", "--all"])
        .arg(out_dir.join("pack"))
        // It also reads revisions from there.
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("couldn't run git pack-objects")?;
    if !out.status.success() {
        bail!(
            "git pack-objects failed, limited to {max_memory} bytes of memory: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    written_pack(out_dir, &out.stdout).await
}

/// New blob objects `new_sha` introduces on top of `have_tips` (same
/// exclusion set [`pack_objects_for_push`] uses), filtered to ones over
/// `max_size` bytes. Used by the pre-receive hook (`mirror::hook`) to
/// reject a push containing a big blob that was never converted to an LFS
/// pointer client-side — rewriting the blob after the fact isn't an option,
/// the client already signed tree/commit hashes over its real content.
/// Only reads object headers (`cat-file --batch-check`), never blob
/// content, so this stays cheap even for a multi-gigabyte blob.
pub async fn oversized_new_blobs(
    git_dir: &Path,
    new_sha: &str,
    have_tips: &[String],
    max_size: u64,
) -> Result<Vec<(String, u64)>> {
    let input = rev_walk_input([new_sha], have_tips)?;
    let rev_list_args = [OsStr::new("rev-list"), OsStr::new("--objects"), OsStr::new("--stdin")];
    let objects = run_with_stdin(git_dir, &rev_list_args, &input).await?;
    if objects.trim_ascii().is_empty() {
        return Ok(Vec::new());
    }

    // `rev-list --objects` lines are `<sha>[ <path>]` — path present for
    // blobs/trees reached through a named tree entry, absent for commits
    // and any object git can't attach a path to. `cat-file --batch-check`
    // wants one bare sha per line, not the path suffix — feeding it the raw
    // `rev-list` output makes every line "missing" (git tries to resolve
    // "<sha> <path>" as a single revision).
    let text = String::from_utf8_lossy(&objects);
    let mut paths_by_sha: HashMap<&str, &str> = HashMap::new();
    let mut shas = String::new();
    for line in text.lines() {
        let mut it = line.splitn(2, ' ');
        let Some(sha) = it.next() else { continue };
        if let Some(path) = it.next().filter(|p| !p.is_empty()) {
            paths_by_sha.insert(sha, path);
        }
        shas.push_str(sha);
        shas.push('\n');
    }

    let mut child = git_command()
        .env("GIT_DIR", git_dir)
        .arg("cat-file")
        .arg("--batch-check=%(objectname) %(objecttype) %(objectsize)")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("couldn't run git cat-file --batch-check")?;
    let mut stdin = child.stdin.take().context("cat-file --batch-check stdin")?;
    stdin
        .write_all(shas.as_bytes())
        .await
        .context("writing object list to git cat-file --batch-check")?;
    drop(stdin); // batch-check reads until EOF and only then answers.

    let out = child
        .wait_with_output()
        .await
        .context("waiting for git cat-file --batch-check")?;
    if !out.status.success() {
        bail!(
            "git cat-file --batch-check failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let mut oversized = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = line.split(' ');
        let (Some(sha), Some(kind), Some(size)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if kind != "blob" {
            continue;
        }
        let Ok(size) = size.parse::<u64>() else { continue };
        if size > max_size {
            let display = paths_by_sha.get(sha).copied().unwrap_or(sha).to_string();
            oversized.push((display, size));
        }
    }
    Ok(oversized)
}

/// New commit shas `new_sha` introduces on top of `have_tips` — same
/// exclusion-set convention [`oversized_new_blobs`] uses, just plain
/// `rev-list` (no `--objects`) since only commits, not every blob/tree,
/// matter for a signed-commit check. Used by the pre-receive hook
/// (`mirror::hook`) to enumerate exactly the commits a push actually
/// introduces to a `require_signed_commits` branch — not the whole
/// branch's history, which would re-check commits a prior, already-accepted
/// push already covered.
pub async fn new_commit_shas(git_dir: &Path, new_sha: &str, have_tips: &[String]) -> Result<Vec<String>> {
    let input = rev_walk_input([new_sha], have_tips)?;
    let out = run_with_stdin(git_dir, &[OsStr::new("rev-list"), OsStr::new("--stdin")], &input).await?;
    Ok(String::from_utf8_lossy(&out).lines().map(str::to_string).collect())
}

/// A pack name no other upload has used or will: `pack-` and as many random
/// hex digits as `content_hash` has, since a stored pack's object format is
/// read off the length of its name.
///
/// Git's own name is a hash of the pack, so packing the same objects again
/// gives the same one. A push retried during a repack would then upload over
/// a pack the repack has already listed for deletion, and lose it.
pub(crate) fn unique_pack_name(content_hash: &str) -> String {
    let mut id = String::with_capacity(content_hash.len() + 16);
    while id.len() < content_hash.len() {
        id.push_str(&format!("{:016x}", rand::random::<u64>()));
    }
    id.truncate(content_hash.len());
    format!("pack-{id}")
}

/// Writes to `idx` an index of the pack at `pack`, for one that came without.
///
/// # Errors
///
/// `pack` is damaged, of another object format, or needs an object that it
/// doesn't hold.
pub(crate) async fn index_pack(pack: &Path, idx: &Path, format: ObjectFormat) -> Result<()> {
    let format = format!("--object-format={format}");
    let args = [
        OsStr::new("index-pack"),
        OsStr::new("--no-rev-index"),
        OsStr::new(&format),
        OsStr::new("-o"),
        idx.as_os_str(),
        pack.as_os_str(),
    ];
    run(None, &args).await?;
    Ok(())
}

/// The ids among `shas` that `git_dir` holds no object for, asked in one
/// `git cat-file --batch-check` however many there are.
pub async fn missing_objects<'a>(git_dir: &Path, shas: impl IntoIterator<Item = &'a str>) -> Result<HashSet<String>> {
    let mut input = String::new();
    for sha in shas {
        input.push_str(sha);
        input.push('\n');
    }
    if input.is_empty() {
        return Ok(HashSet::new());
    }
    let args = [OsStr::new("cat-file"), OsStr::new("--batch-check")];
    let out = run_with_stdin(git_dir, &args, input.as_bytes()).await?;
    Ok(String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|line| line.strip_suffix(" missing"))
        .map(str::to_string)
        .collect())
}

/// The files `pack-objects <out_dir>/pack` wrote, named by the pack sha it
/// printed.
fn pack_files(out_dir: &Path, stdout: &[u8]) -> Result<PackFiles> {
    let sha = String::from_utf8_lossy(stdout).trim().to_string();
    if sha.is_empty() {
        bail!("git pack-objects returned no pack sha");
    }
    Ok(PackFiles {
        base_name: unique_pack_name(&sha),
        pack_path: out_dir.join(format!("pack-{sha}.pack")),
        idx_path: out_dir.join(format!("pack-{sha}.idx")),
    })
}

/// Base names (no extension) of the packs already present in the local
/// objects/pack.
pub async fn local_pack_names(git_dir: &Path) -> Result<HashSet<String>> {
    let dir = objects_pack_dir(git_dir);
    let mut names = HashSet::new();
    let mut entries = match tokio::fs::read_dir(&dir).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(names),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    while let Some(entry) = entries
        .next_entry()
        .await
        .with_context(|| format!("reading {}", dir.display()))?
    {
        let file_name = entry.file_name();
        if let Some(base) = file_name.to_string_lossy().strip_suffix(".pack") {
            names.insert(base.to_string());
        }
    }
    Ok(names)
}

pub fn objects_pack_dir(git_dir: &Path) -> PathBuf {
    git_dir.join("objects").join("pack")
}

/// Full ref names (`refs/heads/...`, `refs/tags/...`) present in the repo.
pub async fn list_refs(git_dir: &Path) -> Result<Vec<String>> {
    let out = run_text(
        Some(git_dir),
        &[
            OsStr::new("for-each-ref"),
            OsStr::new("--format=%(refname)"),
            OsStr::new("refs/"),
        ],
    )
    .await?;
    Ok(out.lines().map(str::to_string).collect())
}

/// Every ref and the sha it currently points to — same set [`list_refs`]
/// lists, plus the value [`sync_bare_repo_from_s3`]-style callers need to
/// tell an already-correct ref apart from one that actually needs writing.
pub(crate) async fn list_refs_with_oids(git_dir: &Path) -> Result<HashMap<String, String>> {
    let out = run_text(
        Some(git_dir),
        &[
            OsStr::new("for-each-ref"),
            OsStr::new("--format=%(refname) %(objectname)"),
            OsStr::new("refs/"),
        ],
    )
    .await?;
    Ok(out
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(name, sha)| (name.to_string(), sha.to_string()))
        .collect())
}

pub async fn update_ref(git_dir: &Path, name: &str, sha: &str) -> Result<()> {
    run_writer(
        git_dir,
        &[
            OsStr::new("update-ref"),
            OsStr::new("--end-of-options"),
            OsStr::new(name),
            OsStr::new(sha),
        ],
        b"",
    )
    .await?;
    Ok(())
}

pub async fn delete_ref(git_dir: &Path, name: &str) -> Result<()> {
    run_writer(
        git_dir,
        &[
            OsStr::new("update-ref"),
            OsStr::new("-d"),
            OsStr::new("--end-of-options"),
            OsStr::new(name),
        ],
        b"",
    )
    .await?;
    Ok(())
}

pub async fn set_head(git_dir: &Path, target_ref: &str) -> Result<()> {
    run_writer(
        git_dir,
        &[
            OsStr::new("symbolic-ref"),
            OsStr::new("--end-of-options"),
            OsStr::new("HEAD"),
            OsStr::new(target_ref),
        ],
        b"",
    )
    .await?;
    Ok(())
}

/// Default cap on a single pack `repack` produces, unless the caller asks
/// for a different one — 1 GiB. A repo whose whole history is smaller than
/// this repacks into one pack same as always; the cap only bites once a
/// repo actually has enough history to matter, which is exactly the case
/// where a single unbounded pack becomes a problem (every download, every
/// future repack, and any future lazy-fetch scheme all size themselves off
/// the pack's own size, not the repo's).
pub const DEFAULT_MAX_PACK_SIZE_BYTES: u64 = 1024 * 1024 * 1024;

/// `git repack -a -d --max-pack-size=<max_pack_size_bytes>`: repacks every
/// object reachable from any ref into as few new packs as fit under that
/// cap, and deletes the now-redundant old ones from the local
/// `objects/pack/` dir — used by `crate::maintenance::repack` to consolidate a repo's
/// accumulated small packs (one per push, see the "no repack remoto"
/// limitation in the README) into fewer ones before re-uploading, without
/// ever collapsing a large repo's whole history into one unbounded pack.
/// Only ever run against a throwaway mirror that's just been freshly synced
/// from S3 (every object the repo actually has, nothing more): running it
/// against a mirror with in-flight local changes would be pointless (there
/// aren't any) and against one that's stale would produce a pack missing
/// objects the bucket already has.
pub async fn repack(git_dir: &Path, max_pack_size_bytes: u64) -> Result<()> {
    let max_pack_size_arg = format!("--max-pack-size={max_pack_size_bytes}");
    run(
        Some(git_dir),
        &[
            OsStr::new("repack"),
            OsStr::new("-a"),
            OsStr::new("-d"),
            OsStr::new("--quiet"),
            OsStr::new(&max_pack_size_arg),
        ],
    )
    .await?;
    Ok(())
}

/// `git fsck --connectivity-only`: every object reachable from a ref exists,
/// without hashing blobs. Returns git's complaints, empty when the repo is
/// sound. Read-only; `--no-dangling` because unreachable leftovers of a
/// force-push aren't damage.
///
/// # Errors
///
/// Only when git can't run at all or doesn't finish within `limit` (it is
/// killed then); a damaged repo is a non-empty `Ok`.
pub async fn fsck_connectivity(git_dir: &Path, limit: std::time::Duration) -> Result<Vec<String>> {
    let mut cmd = git_command();
    cmd.env("GIT_DIR", git_dir)
        .args(["fsck", "--connectivity-only", "--no-dangling", "--no-progress"]);
    // Dropping the output future on timeout drops the child, and kill_on_drop reaps it.
    let out = tokio::time::timeout(limit, cmd.output())
        .await
        .map_err(|_| anyhow::anyhow!("git fsck didn't finish within {}s and was killed", limit.as_secs()))?
        .context("couldn't run git fsck")?;
    if out.status.success() {
        return Ok(Vec::new());
    }
    let problems: Vec<String> = String::from_utf8_lossy(&out.stderr)
        .lines()
        .chain(String::from_utf8_lossy(&out.stdout).lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    Ok(if problems.is_empty() {
        vec![format!("git fsck exited with {}", out.status)]
    } else {
        problems
    })
}

/// Config a mirror must carry so git never packs on its own: its pack set has to stay the bucket's, and
/// a pack git folds under a new name makes the next sync download everything again.
const NO_AUTO_MAINTENANCE: [(&str, &str); 4] = [
    ("gc.auto", "0"),
    ("gc.autodetach", "false"),
    ("receive.autogc", "false"),
    ("maintenance.auto", "false"),
];

/// Sets [`NO_AUTO_MAINTENANCE`] in `git_dir`'s config. Idempotent: one `git config --list` when all of
/// it is already there, which is every open but the first.
pub async fn disable_auto_maintenance(git_dir: &Path) -> Result<()> {
    let current = run_text(
        Some(git_dir),
        &[OsStr::new("config"), OsStr::new("--local"), OsStr::new("--list")],
    )
    .await?;
    for (key, value) in NO_AUTO_MAINTENANCE {
        let set = current.lines().any(|line| {
            line.split_once('=')
                .is_some_and(|(k, v)| k.eq_ignore_ascii_case(key) && v == value)
        });
        if !set {
            stale_locks::clear_one(&git_dir.join("config.lock")).await;
            run_writer(
                git_dir,
                &[
                    OsStr::new("config"),
                    OsStr::new("--local"),
                    OsStr::new(key),
                    OsStr::new(value),
                ],
                b"",
            )
            .await?;
        }
    }
    Ok(())
}

/// `git init --bare` in `format`, never the server git's
/// `init.defaultObjectFormat` (see [`ObjectFormat`]).
pub async fn init_bare(path: &Path, format: ObjectFormat) -> Result<()> {
    tokio::fs::create_dir_all(path)
        .await
        .with_context(|| format!("creating {}", path.display()))?;
    let format_arg = format!("--object-format={format}");
    run_writer(
        path,
        &[
            OsStr::new("init"),
            OsStr::new("--bare"),
            OsStr::new("--quiet"),
            OsStr::new(&format_arg),
            OsStr::new("--end-of-options"),
            path.as_os_str(),
        ],
        b"",
    )
    .await?;
    Ok(())
}
