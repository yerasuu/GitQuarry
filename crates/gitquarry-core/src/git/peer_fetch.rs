//! git runs against a linked peer's URL (federation layer 2). The peer
//! decides how long it takes to answer and how much it sends, so every run
//! here is bounded in time, in memory and in the size of the pack it writes.

use super::peer_watch::{note_progress, stalled, without_progress};
use super::remote_output::{MAX_STDOUT, RemoteFlood, read_stderr, read_stdout_up_to};
use super::{apply_ref_changes, describe, list_refs, run_writer, set_head};
use crate::peer_guard::CheckedPeerUrl;
use anyhow::{Context, Result, anyhow, bail};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process_group};
use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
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
    /// Memory each git process of a run may allocate; the packs it maps don't
    /// count. git holds a peer's whole list of refs before it does anything
    /// with it, and nothing else limits how long that list is.
    pub max_memory_bytes: u64,
    /// Refs the mirror may hold, one with a very deep name counting as
    /// several: git writes each new one as a file of its own, with the
    /// directories in its name, before they can be packed into one, and a
    /// file system runs out of those long before the disk is full.
    pub max_refs: u64,
}

impl PeerFetchLimits {
    /// # Errors
    ///
    /// [`RemoteFlood`] if `weight`, as [`weigh_refs`] gives it, is over the
    /// limit.
    pub(super) fn check_refs(&self, weight: u64) -> Result<(), RemoteFlood> {
        if weight > self.max_refs {
            return Err(RemoteFlood::too_many_refs(self.max_refs));
        }
        Ok(())
    }
}

/// What refs count for against [`PeerFetchLimits::max_refs`]: one for every
/// four parts of a name, or fewer, so that a name of a thousand directories is
/// not taken for one file.
pub(super) fn weigh_refs(names: impl Iterator<Item = impl AsRef<str>>) -> u64 {
    names
        .map(|name| name.as_ref().split('/').count().div_ceil(4) as u64)
        .sum()
}

impl Default for PeerFetchLimits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(600),
            max_pack_bytes: 1024 * 1024 * 1024,
            // Over two million refs.
            max_memory_bytes: 1024 * 1024 * 1024,
            // Far more than ordinary repos have. The first fetch holds its slot
            // while git writes a file for each, which takes minutes for
            // several times as many.
            max_refs: 100_000,
        }
    }
}

/// A peer that stops sending is dropped after a minute rather than at the end
/// of the whole timeout: until then it holds one of the few fetch slots
/// (`mirror::peer`) and the mirror's lock. One that sends just enough to pass
/// is left to [`stalled`].
const STALL_ARGS: [&str; 4] = ["-c", "http.lowSpeedLimit=1000", "-c", "http.lowSpeedTime=60"];

/// How much a fetch may print about the refs it would change. Each line holds
/// two ids where [`MAX_STDOUT`] allows for one, so this leaves room for every
/// ref a first fetch can list.
const MAX_UPDATES: usize = 2 * MAX_STDOUT;

/// Mirrors a linked peer's entire ref set into `bare_repo` via a real `git
/// fetch` against its own URL — federation layer 2's remote-content sync
/// (`docs/federation-concept.md`). `--prune` makes local refs
/// match the peer's exactly (added, moved, or removed), same "sync = full
/// reconciliation, not just fast-forward" semantics
/// `mirror::sync_bare_repo_from_s3` gets for free from its own
/// manifest-diff loop.
///
/// A ref the peer has and git refuses to write is left out, with a warning,
/// and doesn't fail the fetch: see [`apply_ref_changes`]. So is one whose name
/// isn't UTF-8, which nothing here could ask for by its name.
///
/// The URL is peer-controlled, so it goes after `--end-of-options` like
/// every other untrusted arg this module passes to git.
///
/// # Errors
///
/// git failing, or a run going past `limits`, its peer stalling or sending more
/// than any repository needs ([`RemoteFlood`]): then git is killed and the
/// partial pack it left is removed. A refused fetch changes no ref, but one
/// refused for the refs it brought leaves its whole pack, which nothing uses.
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
        // Receives and checks the pack, but only prints what it would do to
        // the refs: git has no limit on how many it writes, and says nothing
        // about them until it has.
        OsStr::new("--dry-run"),
        OsStr::new("--porcelain"),
        // Not a terminal, so git would print none, and `stalled` has to see
        // the end of the transfer.
        OsStr::new("--progress"),
        OsStr::new("--prune"),
        // The refspec has the tags already; following them too lists each one
        // twice.
        OsStr::new("--no-tags"),
        OsStr::new("--end-of-options"),
        OsStr::new(peer.url()),
        OsStr::new("+refs/*:refs/*"),
    ];
    let updates = match run_peer(Some(bare_repo), peer, &args, limits, MAX_UPDATES).await {
        Ok(updates) => updates,
        Err(e) => {
            if remove_partial_packs(bare_repo).await >= limits.max_pack_bytes {
                bail!(
                    "fetching {} was stopped: the peer sent more than {} bytes",
                    peer.url(),
                    limits.max_pack_bytes
                );
            }
            return Err(e);
        }
    };
    apply_updates(bare_repo, &updates, limits).await?;

    if let Some(target) = remote_head_symref(peer, limits).await?
        && list_refs(bare_repo).await?.iter().any(|r| r == &target)
    {
        set_head(bare_repo, &target).await?;
    }
    Ok(())
}

/// Makes the changes `git fetch --porcelain` printed (`<flag> <old id> <new
/// id> <ref>`, with an id of zeros for no ref), if the mirror stays within
/// `limits.max_refs` with them.
async fn apply_updates(bare_repo: &Path, printed: &[u8], limits: &PeerFetchLimits) -> Result<()> {
    let is_none = |oid: &str| oid.bytes().all(|b| b == b'0');
    let unreadable = |line: &[u8]| {
        let line = String::from_utf8_lossy(line);
        anyhow!("git fetch printed an update that can't be read: {line:?}")
    };
    let mut updates = Vec::new();
    let mut deletes = Vec::new();
    let mut added = 0;
    let mut not_utf8 = 0;
    for line in printed.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
        // The flag of a fast-forward is a space.
        let mut fields = line.get(2..).unwrap_or_default().splitn(3, |b| *b == b' ');
        let (Some(old), Some(new), Some(name)) = (fields.next(), fields.next(), fields.next()) else {
            return Err(unreadable(line));
        };
        // Written with U+FFFD in place of what can't be read, it would be a
        // branch the peer doesn't have: the next fetch deletes and creates that
        // one name, which git refuses along with every other change, as it does
        // for two names that differ in those bytes only.
        let Ok(name) = str::from_utf8(name) else {
            not_utf8 += 1;
            continue;
        };
        let (Ok(old), Ok(new)) = (str::from_utf8(old), str::from_utf8(new)) else {
            return Err(unreadable(line));
        };
        if is_none(new) {
            deletes.push(name.to_owned());
            continue;
        }
        if is_none(old) {
            added += weigh_refs(std::iter::once(name));
        }
        updates.push((name.to_owned(), new.to_owned()));
    }
    if not_utf8 > 0 {
        tracing::warn!(
            mirror = %bare_repo.display(),
            count = not_utf8,
            "refs of a peer whose names aren't UTF-8 were left out of a fetch"
        );
    }
    let held = weigh_refs(list_refs(bare_repo).await?.iter());
    let deleted = weigh_refs(deletes.iter());
    limits.check_refs((held + added).saturating_sub(deleted))?;

    apply_ref_changes(bare_repo, &updates, &deletes).await?;
    // Otherwise every ref stays a file, in every mirror. Without looking at
    // `updates`, because an earlier fetch may have been dropped before this.
    run_writer(bare_repo, &[OsStr::new("pack-refs"), OsStr::new("--all")], b"").await?;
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
    let out = run_peer(None, peer, &args, limits, MAX_STDOUT).await?;
    Ok(String::from_utf8_lossy(&out).lines().find_map(|line| {
        line.strip_prefix("ref: ")
            .and_then(|rest| rest.split('\t').next())
            .map(str::to_string)
    }))
}

/// `git <args>` against `peer`, whose URL `args` names, under
/// [`CheckedPeerUrl::git_args`] and [`STALL_ARGS`], and killed once the peer
/// has [`stalled`], it runs past `limits.timeout`, it writes a file larger
/// than `limits.max_pack_bytes`, it allocates more than
/// `limits.max_memory_bytes`, it prints more than `max_stdout`, or more messages
/// than [`super::remote_output`] reads. The size and memory limits are the
/// process's `RLIMIT_FSIZE` and `RLIMIT_DATA`, set by `sh`'s `ulimit` right
/// before it `exec`s git (this crate forbids the `unsafe` a `pre_exec` would
/// need): git and every helper it starts inherit them, and the kernel stops
/// the write or allocation that crosses them, so they hold however fast the
/// peer sends. The arguments reach git as
/// `"$@"`, never through the shell's parser. Dropping the future kills git
/// and its helpers too.
pub(super) async fn run_peer(
    git_dir: Option<&Path>,
    peer: &CheckedPeerUrl,
    args: &[&OsStr],
    limits: &PeerFetchLimits,
    max_stdout: usize,
) -> Result<Vec<u8>> {
    // POSIX `ulimit -f` counts 512-byte blocks.
    let blocks = limits.max_pack_bytes.div_ceil(512).max(1).to_string();
    let memory_kib = limits.max_memory_bytes.div_ceil(1024).to_string();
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
        OsStr::new("ulimit -f \"$1\" && ulimit -d \"$2\" || exit 125; shift 2; exec git \"$@\""),
        OsStr::new("sh"),
        OsStr::new(&blocks),
        OsStr::new(&memory_kib),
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
    let stdout = child.stdout.take().context("git's stdout is not piped")?;
    let stderr = child.stderr.take().context("git's stderr is not piped")?;
    let resolving = AtomicBool::new(false);
    let output = async {
        let (out, err) = tokio::try_join!(
            read_stdout_up_to(stdout, max_stdout),
            read_stderr(stderr, |line| note_progress(line, &resolving))
        )?;
        // Only now: a git reaped while a helper still holds the pipes would
        // leave `group` naming a pid that is free to be used again.
        anyhow::Ok((child.wait().await?, out, err))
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
        let message = without_progress(&err);
        if let Some(flood) = RemoteFlood::from_failed_run(&message, limits.max_memory_bytes) {
            return Err(flood).with_context(|| format!("git {} was stopped", describe(args)));
        }
        bail!("git {} failed: {message}", describe(args));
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
