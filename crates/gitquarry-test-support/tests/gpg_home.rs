//! [`GpgHome`] leaves none of the daemons of its home running.

#![cfg(target_os = "linux")]

use gitquarry_test_support::GpgHome;
use std::process::Command;
use std::time::{Duration, Instant};

/// Command lines of the processes that name `home` in theirs.
fn daemons(home: &str) -> Vec<String> {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| std::fs::read(entry.ok()?.path().join("cmdline")).ok())
        .map(|cmdline| String::from_utf8_lossy(&cmdline).replace('\0', " "))
        .filter(|cmdline| cmdline.contains(home))
        .collect()
}

#[test]
fn dropping_the_home_stops_its_daemons() {
    if Command::new("gpg").arg("--version").output().is_err() {
        return;
    }
    let home = GpgHome::new();
    let made = Command::new("gpg")
        .arg("--homedir")
        .arg(home.path())
        .args(["--batch", "--no-tty", "--pinentry-mode", "loopback", "--passphrase", ""])
        .args(["--quick-gen-key", "test@example.com", "ed25519", "sign", "never"])
        .output()
        .unwrap();
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let path = home.path().to_str().unwrap().to_string();
    assert!(!daemons(&path).is_empty(), "generating a key started no agent");

    drop(home);

    // A daemon told to stop may still be exiting.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !daemons(&path).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(daemons(&path), Vec::<String>::new());
}
