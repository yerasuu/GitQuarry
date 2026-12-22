//! `scripts/bench-large-repo.sh` against the real binary: the timing table
//! comes out with every step. Ignored and gated on `GQ_BENCH=1` so a plain
//! `cargo test` never spends a minute building a synthetic history.
//! Size comes from `GQ_BENCH_COMMITS` and `GQ_BENCH_FILES`, read by the script.

use std::process::Command;

const STEPS: [&str; 9] = [
    "generate history",
    "push (bulk)",
    "sync cold",
    "sync warm",
    "clone",
    "clone --depth=1",
    "clone --filter=blob:none",
    "push (one commit)",
    "web log skip=10000",
];

#[test]
#[ignore]
fn bench_script_prints_a_table_with_every_step() {
    if std::env::var("GQ_BENCH").as_deref() != Ok("1") {
        return;
    }
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/bench-large-repo.sh");
    let out = Command::new("bash")
        .arg(script)
        .env("GQ_BIN", env!("CARGO_BIN_EXE_gitquarry"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.starts_with("| Step | Wall time (ms) |"), "{stdout}");
    for step in STEPS {
        assert!(stdout.contains(&format!("| {step} |")), "missing {step}: {stdout}");
    }
}
