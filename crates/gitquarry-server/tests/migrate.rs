//! `gitquarry migrate` run as the real binary against a local bucket.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A config over an empty local bucket; returns the config and bucket paths.
fn empty_bucket(dir: &Path) -> (PathBuf, PathBuf) {
    let bucket = dir.join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = \"hunter2\"\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();
    (config, bucket)
}

fn migrate(config: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("migrate")
        .args(args)
        .env("GITQUARRY_CONFIG", config)
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

fn log_of(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn a_migration_with_nothing_to_do_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _bucket) = empty_bucket(dir.path());

    let out = migrate(&config, &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let log = log_of(&out);
    // An empty bucket has no grant to index: the pass reports a clean outcome.
    let line = "2 (repo-permission-index): nothing to change";
    assert!(log.contains(line), "missing {line:?} in:\n{log}");
    assert!(!log.contains("contract migration(s) pending"), "{log}");
}

/// Without the operator's statement that the previous release is gone, the
/// contract step refuses before it opens the bucket at all.
#[test]
fn the_contract_step_needs_the_previous_release_retired() {
    let dir = tempfile::tempdir().unwrap();
    let (config, bucket) = empty_bucket(dir.path());

    let out = migrate(&config, &["--contract", "--apply"]);
    assert!(!out.status.success());
    let log = log_of(&out);
    assert!(log.contains("needs --previous-release-retired"), "{log}");
    assert_eq!(std::fs::read_dir(&bucket).unwrap().count(), 0, "the bucket was touched");

    let out = migrate(&config, &["--apply", "--previous-release-retired"]);
    assert!(!out.status.success());
    assert!(log_of(&out).contains("only goes with --contract --apply"));
}

/// The dry run lists every pending migration and names the command that
/// applies them; the real run applies them once, and a rerun finds nothing.
#[test]
fn the_contract_step_lists_then_applies_once() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _bucket) = empty_bucket(dir.path());

    let out = migrate(&config, &["--contract"]);
    assert!(out.status.success(), "{}", log_of(&out));
    let log = log_of(&out);
    for line in [
        "1 (group-members): 0 group(s) checked",
        "gitquarry migrate --contract --apply --previous-release-retired",
    ] {
        assert!(log.contains(line), "missing {line:?} in:\n{log}");
    }

    let out = migrate(&config, &["--contract", "--apply", "--previous-release-retired"]);
    assert!(out.status.success(), "{}", log_of(&out));
    assert!(log_of(&out).contains("3 (reader-floor): nothing to change"));

    let out = migrate(&config, &["--contract", "--apply", "--previous-release-retired"]);
    assert!(out.status.success(), "{}", log_of(&out));
    let log = log_of(&out);
    assert!(log.contains("nothing pending"), "{log}");
}
