//! Bounds the memory a forge can make git hold, with the refs it lists or with
//! the objects it sends.
//!
//! git keeps a remote's whole list of refs in memory before it does anything
//! with it, in each process the list goes through. A limit set on the run, as
//! `gitquarry_mirror_external::git_remote::ls_remote_refs` has, would reach the
//! processes that read or write the pack as well, and what those need grows with
//! the repository: a large one that syncs today would stop doing so. So the
//! processes are watched instead, and those that work on packs have a limit of
//! their own, which only the operator can choose.

use std::path::Path;
use std::time::Duration;

/// What a process can take between two looks is all it can overshoot by.
const CHECK_EVERY: Duration = Duration::from_millis(100);

/// What the process that went over its limit was holding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    Refs,
    Packs,
}

/// Resolves once a process of `leader`, a git run against a forge, holds more
/// than its limit: `max_refs` for git itself and the helpers it passes refs
/// through, `max_packs` for each of the others, which have none without it. The
/// caller kills the run.
///
/// Read from `/proc`, so it never resolves on a system without one, nor for a
/// helper on a Linux that doesn't list a process's children there.
pub async fn remote_run_exceeds(leader: Option<u32>, max_refs: u64, max_packs: Option<u64>) -> Held {
    watch(leader, move |leader| over_limit(leader, max_refs, max_packs)).await
}

/// Resolves once `pid` alone holds more than `max_bytes`, under the same
/// conditions as [`remote_run_exceeds`].
pub(super) async fn process_exceeds(pid: Option<u32>, max_bytes: u64) {
    watch(pid, move |pid| {
        (memory(Path::new(&format!("/proc/{pid}"))) > max_bytes).then_some(())
    })
    .await
}

async fn watch<T: Send + 'static>(pid: Option<u32>, look: impl Fn(u32) -> Option<T> + Copy + Send + 'static) -> T {
    let Some(pid) = pid else {
        return std::future::pending().await;
    };
    loop {
        tokio::time::sleep(CHECK_EVERY).await;
        // A look that panicked says nothing; the next one may.
        if let Ok(Some(found)) = tokio::task::spawn_blocking(move || look(pid)).await {
            return found;
        }
    }
}

/// A process that ends during the walk counts as one that holds nothing.
fn over_limit(leader: u32, max_refs: u64, max_packs: Option<u64>) -> Option<Held> {
    let mut pending = vec![leader];
    while let Some(pid) = pending.pop() {
        let dir = format!("/proc/{pid}");
        let dir = Path::new(&dir);
        let (held, max) = if pid == leader || passes_refs(dir) {
            (Held::Refs, Some(max_refs))
        } else {
            (Held::Packs, max_packs)
        };
        if max.is_some_and(|max| memory(dir) > max) {
            return Some(held);
        }
        pending.extend(children(dir));
    }
    None
}

/// Whether this helper of git's is one that talks to the remote. The others
/// (`index-pack`, `unpack-objects`, `pack-objects`, `rev-list`) work on objects.
/// Those are told by not being these, because a shallow fetch puts options in
/// front of their names.
fn passes_refs(process: &Path) -> bool {
    let command = std::fs::read(process.join("cmdline")).unwrap_or_default();
    let mut args = command.split(|&byte| byte == 0);
    let program = args.next().unwrap_or_default();
    let program = program.rsplit(|&byte| byte == b'/').next().unwrap_or_default();
    // git starts them as `git remote-https`, which starts `git-remote-https`.
    let name = program
        .strip_prefix(b"git-")
        .unwrap_or_else(|| args.next().unwrap_or_default());
    name.starts_with(b"remote-") || name == b"fetch-pack" || name == b"send-pack"
}

/// Bytes only this process has, swapped out or not: the packs it maps aren't
/// its own.
fn memory(process: &Path) -> u64 {
    let status = std::fs::read_to_string(process.join("status")).unwrap_or_default();
    status
        .lines()
        .filter_map(|line| line.strip_prefix("RssAnon:").or_else(|| line.strip_prefix("VmSwap:")))
        .filter_map(|size| size.trim().strip_suffix("kB")?.trim().parse::<u64>().ok())
        .sum::<u64>()
        .saturating_mul(1024)
}

fn children(process: &Path) -> Vec<u32> {
    let threads = std::fs::read_dir(process.join("task")).into_iter().flatten().flatten();
    threads
        .filter_map(|thread| std::fs::read_to_string(thread.path().join("children")).ok())
        .flat_map(|pids| {
            pids.split_whitespace()
                .filter_map(|pid| pid.parse().ok())
                .collect::<Vec<_>>()
        })
        .collect()
}
