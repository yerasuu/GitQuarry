//! Bounds the memory a forge can make git hold with the refs it lists.
//!
//! git keeps a remote's whole list in memory before it does anything with it,
//! in each process the list goes through. A limit set on the run, as
//! `git_remote::ls_remote_refs` has, would reach the processes that read or write
//! the pack as well, and what those need grows with the repository: a large one
//! that syncs today would stop doing so. So the processes that hold refs are
//! watched instead, and only those.

use std::path::Path;
use std::time::Duration;

/// What a process can take between two looks is all it can overshoot by.
const CHECK_EVERY: Duration = Duration::from_millis(100);

/// Resolves once `leader`, a git run against a forge, or one of the helpers it
/// passes refs through holds more than `max_bytes`. The caller kills the run.
///
/// Read from `/proc`, so it never resolves on a system without one, nor for a
/// helper on a Linux that doesn't list a process's children there.
pub(crate) async fn exceeded(leader: Option<u32>, max_bytes: u64) {
    let Some(leader) = leader else {
        return std::future::pending().await;
    };
    loop {
        tokio::time::sleep(CHECK_EVERY).await;
        // A look that panicked says nothing; the next one may.
        if tokio::task::spawn_blocking(move || any_exceeds(leader, max_bytes))
            .await
            .unwrap_or(false)
        {
            return;
        }
    }
}

/// A process that ends during the walk counts as one that holds nothing.
fn any_exceeds(leader: u32, max_bytes: u64) -> bool {
    let mut pending = vec![leader];
    while let Some(pid) = pending.pop() {
        let dir = format!("/proc/{pid}");
        let dir = Path::new(&dir);
        if (pid == leader || passes_refs(dir)) && memory(dir) > max_bytes {
            return true;
        }
        pending.extend(children(dir));
    }
    false
}

/// Whether this helper of git's is one that talks to the remote. The others
/// (`index-pack`, `pack-objects`, `rev-list`) work on objects.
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
