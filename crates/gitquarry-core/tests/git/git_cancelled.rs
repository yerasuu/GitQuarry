//! A git whose caller is gone (a client that left, a timeout) stops with it,
//! unless it writes the mirror's refs or config, where a killed one would leave
//! its lock files.
#![cfg(target_os = "linux")]

use gitquarry_core::git::{self, browse};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SHA: &str = "1111111111111111111111111111111111111111";

/// A repo no git gets past opening: its config includes a FIFO nobody writes to.
fn stuck_repo(root: &Path) -> PathBuf {
    let bare = root.join("stuck.git");
    let init = std::process::Command::new("git")
        .args(["init", "-q", "--bare"])
        .arg(&bare)
        .status()
        .unwrap();
    assert!(init.success());
    let fifo = std::process::Command::new("mkfifo")
        .arg(bare.join("fifo"))
        .status()
        .unwrap();
    assert!(fifo.success());
    let mut config = std::fs::read_to_string(bare.join("config")).unwrap();
    config.push_str("[include]\n\tpath = fifo\n");
    std::fs::write(bare.join("config"), config).unwrap();
    bare
}

/// The git processes at work in `bare`, by `GIT_DIR` or working directory.
fn running_in(bare: &Path) -> Vec<String> {
    let path = bare.as_os_str().as_bytes();
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter(|process| {
            let dir = process.path();
            let command = std::fs::read(dir.join("cmdline")).unwrap_or_default();
            command.starts_with(b"git\0")
                && (std::fs::read_link(dir.join("cwd")).is_ok_and(|cwd| cwd == bare)
                    || std::fs::read(dir.join("environ"))
                        .is_ok_and(|env| env.windows(path.len()).any(|window| window == path)))
        })
        .map(|process| process.file_name().to_string_lossy().into_owned())
        .collect()
}

async fn eventually(met: impl Fn() -> bool) -> bool {
    for _ in 0..250 {
        if met() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// Drops `call` once its git is running and tells whether that git ended.
async fn ends_with_its_caller<T>(bare: &Path, call: impl Future<Output = T>) -> bool {
    tokio::select! {
        _ = call => panic!("git got past the FIFO"),
        started = eventually(|| !running_in(bare).is_empty()) => assert!(started, "no git was started"),
    }
    eventually(|| running_in(bare).is_empty()).await
}

fn kill(pids: Vec<String>) {
    for pid in pids {
        let _ = std::process::Command::new("kill").arg(pid).status();
    }
}

#[tokio::test]
async fn a_git_that_reads_ends_with_its_caller() {
    let dir = tempfile::tempdir().unwrap();
    let bare = stuck_repo(dir.path());
    let who = ("A", "a@example.com", "2026-01-01T00:00:00Z");
    let mut left = Vec::new();
    macro_rules! check {
        ($($name:literal: $call:expr,)*) => {$(
            if !ends_with_its_caller(&bare, $call).await {
                left.push($name);
                kill(running_in(&bare));
            }
        )*};
    }
    check! {
        "rev-list": git::rev_list_count(&bare, "main"),
        "cat-file --batch-check": git::missing_objects(&bare, [SHA]),
        "merge-base": git::is_ancestor(&bare, SHA, SHA),
        "objects_complete": git::objects_complete(&bare, SHA),
        "merge-tree": git::merge_tree(&bare, SHA, SHA, None),
        "commit-tree": git::commit_tree(&bare, SHA, &[], "m", who, who, None),
        "resolve_head": browse::resolve_head(&bare),
        "resolve_commit": browse::resolve_commit(&bare, "main"),
        "signed_shas": browse::signed_shas(&bare, &[SHA]),
        "diff": browse::diff_range(&bare, SHA, SHA, 1024),
    }
    assert!(left.is_empty(), "still running after their caller left: {left:?}");
}

#[tokio::test]
async fn a_git_that_writes_refs_outlives_its_caller() {
    let dir = tempfile::tempdir().unwrap();
    let bare = stuck_repo(dir.path());

    let started = tokio::select! {
        _ = git::update_ref(&bare, "refs/heads/main", SHA) => panic!("git got past the FIFO"),
        started = eventually(|| !running_in(&bare).is_empty()) => started,
    };
    assert!(started, "no git was started");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let running = running_in(&bare);
    kill(running.clone());
    assert_eq!(running.len(), 1);
}
