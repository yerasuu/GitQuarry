//! git runs against a linked peer's URL (federation layer 2). The peer
//! decides how long it takes to answer and how much it sends, so every run
//! here is bounded in time and in the size of the pack it writes.

use super::peer_watch::{read_stderr, stalled, without_progress};
use super::{describe, list_refs, set_head};
use crate::peer_guard::CheckedPeerUrl;
use anyhow::{Context, Result, anyhow, bail};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process_group};
use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// What one fetch from a peer may cost this server.
#[derive(Debug, Clone, Copy)]
pub struct PeerFetchLimits {
    /// Wall-clock time for each git run against the peer, after which git is
    /// killed: a peer that trickles bytes or never answers would otherwise
    /// hold the mirror's lock, and the search that shares it, for as long
    /// as it likes.
    pub timeout: Duration,
    /// Largest file the fetch may write, which with `fetch.unpackLimit=1` is
    /// the one pack it receives.
    pub max_pack_bytes: u64,
}

impl Default for PeerFetchLimits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(600),
            max_pack_bytes: 1024 * 1024 * 1024,
        }
    }
}

/// A peer that stops sending is dropped after a minute rather than at the end
/// of the whole timeout: until then it holds one of the few fetch slots
/// (`mirror::peer`) and the mirror's lock. One that sends just enough to pass
/// is left to [`stalled`].
const STALL_ARGS: [&str; 4] = ["-c", "http.lowSpeedLimit=1000", "-c", "http.lowSpeedTime=60"];

/// Mirrors a linked peer's entire ref set into `bare_repo` via a real `git
/// fetch` against its own URL — federation layer 2's remote-content sync
/// (`docs/federation-concept.md`). `--prune --prune-tags` makes local refs
/// match the peer's exactly (added, moved, or removed), same "sync = full
/// reconciliation, not just fast-forward" semantics
/// `mirror::sync_bare_repo_from_s3` gets for free from its own
/// manifest-diff loop.
///
/// The URL is peer-controlled, so it goes after `--end-of-options` like
/// every other untrusted arg this module passes to git.
///
/// # Errors
///
/// git failing, or a run going past `limits` or its peer stalling: then git is killed and the
/// partial pack it left is removed, so a refused fetch changes nothing.
pub async fn fetch_remote_url(bare_repo: &Path, peer: &CheckedPeerUrl, limits: &PeerFetchLimits) -> Result<()> {
    // An earlier fetch whose request went away was killed with nobody left
    // to do this. The caller holds the mirror, so none of them is in use.
    remove_partial_packs(bare_repo).await;
    let args = [
        // Always one pack, never loose objects, so the size limit on a
        // single file bounds the whole fetch.
        OsStr::new("-c"),
        OsStr::new("fetch.unpackLimit=1"),
        OsStr::new("fetch"),
        // Not a terminal, so git would print none, and `stalled` has to see
        // the end of the transfer.
        OsStr::new("--progress"),
        OsStr::new("--prune"),
        OsStr::new("--prune-tags"),
        OsStr::new("--end-of-options"),
        OsStr::new(peer.url()),
        OsStr::new("+refs/*:refs/*"),
    ];
    if let Err(e) = run_peer(Some(bare_repo), peer, &args, limits).await {
        if remove_partial_packs(bare_repo).await >= limits.max_pack_bytes {
            bail!(
                "fetching {} was stopped: the peer sent more than {} bytes",
                peer.url(),
                limits.max_pack_bytes
            );
        }
        return Err(e);
    }

    if let Some(target) = remote_head_symref(peer, limits).await?
        && list_refs(bare_repo).await?.iter().any(|r| r == &target)
    {
        set_head(bare_repo, &target).await?;
    }
    Ok(())
}

/// `git ls-remote --symref <url> HEAD`'s target ref, if the peer advertises
/// one — `None` if it doesn't (a missing/unreadable HEAD symref just leaves
/// `bare_repo`'s existing HEAD, whatever it already was, untouched), never
/// an error over this alone: a peer not advertising a symref is a shrug, not
/// a failed sync.
async fn remote_head_symref(peer: &CheckedPeerUrl, limits: &PeerFetchLimits) -> Result<Option<String>> {
    let args = [
        OsStr::new("ls-remote"),
        OsStr::new("--symref"),
        OsStr::new("--end-of-options"),
        OsStr::new(peer.url()),
        OsStr::new("HEAD"),
    ];
    let out = run_peer(None, peer, &args, limits).await?;
    Ok(String::from_utf8_lossy(&out).lines().find_map(|line| {
        line.strip_prefix("ref: ")
            .and_then(|rest| rest.split('\t').next())
            .map(str::to_string)
    }))
}

/// `git <args>` against `peer`, whose URL `args` names, under
/// [`CheckedPeerUrl::git_args`] and [`STALL_ARGS`], and killed once the peer
/// has [`stalled`], it runs past `limits.timeout` or it writes a file larger
/// than `limits.max_pack_bytes`. The size limit is the process's
/// `RLIMIT_FSIZE`, set by `sh`'s `ulimit` right before it `exec`s git (this
/// crate forbids the `unsafe` a `pre_exec` would need): git and every helper
/// it starts inherit it, and the kernel stops the write that crosses it, so
/// the limit holds however fast the peer sends. The arguments reach git as
/// `"$@"`, never through the shell's parser. Dropping the future kills git
/// and its helpers too.
pub(super) async fn run_peer(
    git_dir: Option<&Path>,
    peer: &CheckedPeerUrl,
    args: &[&OsStr],
    limits: &PeerFetchLimits,
) -> Result<Vec<u8>> {
    // POSIX `ulimit -f` counts 512-byte blocks.
    let blocks = limits.max_pack_bytes.div_ceil(512).max(1).to_string();
    let mut cmd = Command::from(gitquarry_config::child_command("sh"));
    match git_dir {
        Some(dir) => cmd.env("GIT_DIR", dir),
        // Without a repository git looks for one from the working directory
        // up, and the server may have been started inside a checkout whose
        // config is no more this peer's business than the operator's.
        None => cmd.current_dir("/"),
    };
    isolate(&mut cmd);
    cmd.args([
        OsStr::new("-c"),
        OsStr::new("ulimit -f \"$1\" || exit 125; shift; exec git \"$@\""),
        OsStr::new("sh"),
        OsStr::new(&blocks),
    ])
    .args(peer.git_args())
    .args(STALL_ARGS)
    .args(["-c", "credential.helper="])
    .args(args)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    // The group `KillGroup` signals; git's helpers inherit it.
    .process_group(0)
    // Reaps git itself once `KillGroup` has killed it.
    .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("couldn't run git {}", describe(args)))?;
    // Declared after `child` so it drops first: git is not reaped yet then,
    // so its pid can't have become another process's group.
    let mut group = KillGroup::led_by(child.id());
    let mut stdout = child.stdout.take().context("git's stdout is not piped")?;
    let stderr = child.stderr.take().context("git's stderr is not piped")?;
    let resolving = AtomicBool::new(false);
    let output = async {
        let mut out = Vec::new();
        let (_, err) = tokio::try_join!(stdout.read_to_end(&mut out), read_stderr(stderr, &resolving))?;
        // Only now: a git reaped while a helper still holds the pipes would
        // leave `group` naming a pid that is free to be used again.
        Ok::<_, std::io::Error>((child.wait().await?, out, err))
    };
    let (status, out, err) = tokio::select! {
        output = tokio::time::timeout(limits.timeout, output) => output
            .map_err(|_| {
                anyhow!(
                    "git {} didn't finish within {}s and was killed",
                    describe(args),
                    limits.timeout.as_secs()
                )
            })?
            .with_context(|| format!("waiting for git {}", describe(args)))?,
        why = stalled(git_dir, &resolving) => bail!("git {} was killed: {why}", describe(args)),
    };
    // The pipes reached their end, so no helper is left holding them.
    group.disarm();
    if !status.success() {
        bail!("git {} failed: {}", describe(args), without_progress(&err));
    }
    Ok(out)
}

/// Takes the server account's own git setup away from `cmd`: a peer that
/// answers 401 would otherwise be sent whatever its credential helper or
/// curl's `~/.netrc` has for that host, and an `insteadOf` would send git to
/// an address nobody checked. Nothing a peer fetch needs is lost: a peer's
/// public repos take no credential, its settings travel as `-c` options, and
/// ssh finds `~/.ssh` through the user database rather than `HOME`.
fn isolate(cmd: &mut Command) {
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        // `peer_watch` reads git's progress titles, which are translated.
        .env("LC_ALL", "C")
        // Not a directory, so no dotfile can exist under it.
        .env("HOME", "/dev/null");
}

/// Kills a git run's whole process group when dropped, which is what happens
/// to a run past its timeout and to one whose request went away. Killing git
/// alone is not enough: its `git-remote-http` stays connected to the peer for
/// as long as the peer likes, after the fetch slot it was counted under is
/// free again.
struct KillGroup(Option<Pid>);

impl KillGroup {
    fn led_by(pid: Option<u32>) -> Self {
        Self(pid.and_then(|pid| i32::try_from(pid).ok()).and_then(Pid::from_raw))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for KillGroup {
    fn drop(&mut self) {
        // `SRCH` is a group that already exited on its own.
        if let Some(pid) = self.0
            && let Err(e) = kill_process_group(pid, Signal::KILL)
            && e != Errno::SRCH
        {
            tracing::warn!(error = %e, "couldn't kill a git run against a peer");
        }
    }
}

/// What a stopped `index-pack` leaves in `objects/pack`: its temporary pack
/// and index, never referenced by anything and never cleaned by git itself
/// until a `gc` that mirrors don't run. Returns the size of the largest one,
/// which is the size limit when that is what stopped it.
async fn remove_partial_packs(bare_repo: &Path) -> u64 {
    let mut largest = 0;
    let Ok(mut entries) = tokio::fs::read_dir(bare_repo.join("objects/pack")).await else {
        return largest;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if !entry.file_name().to_string_lossy().starts_with("tmp_") {
            continue;
        }
        if let Ok(meta) = entry.metadata().await {
            largest = largest.max(meta.len());
        }
        if let Err(e) = tokio::fs::remove_file(entry.path()).await {
            tracing::warn!(path = %entry.path().display(), error = %e, "couldn't remove a partial peer pack");
        }
    }
    largest
}
