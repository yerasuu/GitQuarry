//! A scratch keyring must not survive a runtime that shuts down while `gpg` is
//! working in it.

#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// Set for the second run of this binary, whose `gpg` is a stand-in and whose
/// temporary directory is its own.
const LAB: &str = "GITQUARRY_GPG_LAB";

/// Waits for `done`, failing after a bound no healthy run gets near.
fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A killed child stays a zombie until something reaps it.
fn is_running(pid: &str) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        !stat
            .rsplit(") ")
            .next()
            .is_some_and(|rest| rest.starts_with(['Z', 'X']))
    })
}

#[test]
fn shutting_down_the_runtime_leaves_no_scratch_keyring_or_gpg() {
    let lab = tempfile::tempdir().unwrap();
    let tmp = lab.path().join("tmp");
    std::fs::create_dir(&tmp).unwrap();
    let gpg = lab.path().join("gpg");
    let script = format!(
        "#!/bin/sh\necho $$ >'{dir}/pid.new'\nmv '{dir}/pid.new' '{dir}/pid'\nexec sleep 20\n",
        dir = lab.path().display(),
    );
    std::fs::write(&gpg, script).unwrap();
    std::fs::set_permissions(&gpg, std::fs::Permissions::from_mode(0o700)).unwrap();

    let path = std::env::join_paths(
        std::iter::once(lab.path().to_path_buf()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "scratch_home::shut_down_while_gpg_runs"])
        .env("PATH", path)
        .env("TMPDIR", &tmp)
        .env(LAB, lab.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));

    let pid = std::fs::read_to_string(lab.path().join("pid")).unwrap();
    let left: Vec<_> = std::fs::read_dir(&tmp).unwrap().map(|e| e.unwrap().path()).collect();
    assert!(left.is_empty(), "scratch keyrings left behind: {left:?}");
    wait_for("gpg to be killed", || !is_running(pid.trim()));
}

/// The half of [`shutting_down_the_runtime_leaves_no_scratch_keyring_or_gpg`]
/// that needs the stand-in on `PATH`; does nothing in the normal run.
#[test]
fn shut_down_while_gpg_runs() {
    let Some(lab) = std::env::var_os(LAB) else {
        return;
    };
    let pid = Path::new(&lab).join("pid");
    // Multi-thread, as the server's: it closes the blocking pool before it drops
    // the tasks, so nothing a drop defers to the pool runs.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let call = runtime.spawn(gitquarry_gpg::fingerprint("-----BEGIN PGP PUBLIC KEY BLOCK-----"));
    runtime.block_on(async {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !pid.exists() {
            assert!(!call.is_finished() && Instant::now() < deadline, "gpg never ran");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    drop(runtime);
}
