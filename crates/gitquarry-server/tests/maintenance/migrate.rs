//! `gitquarry migrate` run as the real binary against a local bucket.

use gitquarry_core::storage::Backend;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

/// A config over an empty local bucket; returns the config and bucket paths.
fn empty_bucket(dir: &Path) -> (PathBuf, PathBuf) {
    empty_bucket_on("redb", dir)
}

fn empty_bucket_on(engine: &str, dir: &Path) -> (PathBuf, PathBuf) {
    let bucket = dir.join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = {engine:?}\nbucket = {:?}\npassphrase = \"hunter2\"\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();
    (config, bucket)
}

/// [`empty_bucket`] as a server leaves it on its first start.
async fn started_bucket(dir: &Path) -> (PathBuf, PathBuf) {
    let (config, bucket) = empty_bucket(dir);
    let backend = gitquarry_test_support::backend(&bucket);
    gitquarry_core::crypto::bootstrap::get_or_create_cipher(backend.as_ref(), "hunter2")
        .await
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

/// Runs `migrate` with `GITQUARRY_ACTOR` set, as a deploy wrapper would.
fn migrate_as(config: &Path, actor: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("migrate")
        .args(args)
        .env("GITQUARRY_CONFIG", config)
        .env("GITQUARRY_ACTOR", actor)
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

/// The details of the `instance.migrate` entries. The local bucket takes one
/// process at a time, so no `migrate` can run meanwhile.
async fn audited(bucket: &Path) -> Vec<String> {
    audited_in(gitquarry_test_support::backend(bucket)).await
}

async fn audited_in(backend: Arc<dyn Backend>) -> Vec<String> {
    let cipher = gitquarry_core::crypto::bootstrap::get_or_create_cipher(backend.as_ref(), "hunter2")
        .await
        .unwrap();
    let entries = gitquarry_core::storage::audit::list_recent(&backend, &cipher)
        .await
        .unwrap();
    entries
        .into_iter()
        .filter(|e| e.action == "instance.migrate")
        .filter_map(|e| e.detail)
        .collect()
}

fn log_of(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[tokio::test]
async fn a_migration_with_nothing_to_do_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _bucket) = started_bucket(dir.path()).await;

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
#[tokio::test]
async fn the_contract_step_lists_then_applies_once() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _bucket) = started_bucket(dir.path()).await;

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

/// What an operator reads after a contract step that stopped halfway, and what
/// the audit trail keeps of it.
#[tokio::test]
async fn an_incomplete_contract_step_fails_and_says_so_everywhere() {
    let dir = tempfile::tempdir().unwrap();
    let (config, bucket) = started_bucket(dir.path()).await;
    {
        let backend = gitquarry_test_support::backend(&bucket);
        let _ = backend
            .put_cas(".conf/groups/damaged.json", b"not a sealed record".to_vec(), None)
            .await
            .unwrap();
    }

    let out = migrate(&config, &["--contract"]);
    assert!(out.status.success(), "{}", log_of(&out));
    let log = log_of(&out);
    assert!(log.contains("stop the server and its modules"), "{log}");

    let out = migrate(&config, &["--contract", "--apply", "--previous-release-retired"]);
    let log = log_of(&out);
    assert_eq!(out.status.code(), Some(1), "{log}");
    for line in [
        "migration 1 (group-members) is incomplete and stays pending: 1 item(s) were left alone",
        "stop the server and its modules",
    ] {
        assert!(log.contains(line), "missing {line:?} in:\n{log}");
    }

    assert_eq!(
        audited(&bucket).await,
        ["contract step incomplete: 0 migration(s) applied; 1 (group-members) left 1 item(s) and stays pending"]
    );
}

/// The migrations before the one that failed stay applied, so the trail has to
/// tell of them.
#[tokio::test]
async fn a_contract_step_that_ends_in_an_error_is_in_the_audit_trail() {
    let dir = tempfile::tempdir().unwrap();
    let (config, bucket) = empty_bucket_on("files", dir.path());
    let backend = gitquarry_test_support::files_backend(&bucket);
    gitquarry_core::crypto::bootstrap::get_or_create_cipher(backend.as_ref(), "hunter2")
        .await
        .unwrap();
    // A link to itself, so that listing the repos fails, for root too.
    std::os::unix::fs::symlink("repos", bucket.join("repos")).unwrap();

    let out = migrate(&config, &["--contract", "--apply", "--previous-release-retired"]);
    let log = log_of(&out);
    assert_eq!(out.status.code(), Some(1), "{log}");
    assert!(log.contains("data migration 3 (reader-floor)"), "{log}");

    assert_eq!(
        audited_in(backend).await,
        ["contract step failed: 2 migration(s) applied; 3 (reader-floor) stays pending"]
    );
}

/// A contract apply lands in the audit trail as `instance.migrate`, naming
/// the actor from `GITQUARRY_ACTOR` (a deploy wrapper names its driver); a
/// rolling apply, which every ordinary startup runs, records nothing.
#[tokio::test]
async fn a_contract_apply_enters_the_audit_trail_but_a_rolling_one_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _bucket) = started_bucket(dir.path()).await;

    let out = migrate_as(
        &config,
        "deploy",
        &["--contract", "--apply", "--previous-release-retired"],
    );
    assert!(out.status.success(), "{}", log_of(&out));

    let out = migrate_as(&config, "deploy", &["--apply"]);
    assert!(out.status.success(), "{}", log_of(&out));

    // One backend, opened after both child processes are done: the local
    // redb bucket takes an exclusive lock, so an open handle would make the
    // second child fail to open the bucket at all.
    let backend = gitquarry_test_support::backend(&_bucket);
    let cipher = gitquarry_core::crypto::bootstrap::get_or_create_cipher(backend.as_ref(), "hunter2")
        .await
        .unwrap();
    let entries = gitquarry_core::storage::audit::list_recent(&backend, &cipher)
        .await
        .unwrap();
    let entry = entries
        .iter()
        .find(|e| e.action == "instance.migrate")
        .expect("the contract apply left no audit entry");
    assert_eq!(entry.actor, "deploy");
    assert_eq!(entry.target, "main");
    assert!(
        entries
            .iter()
            .all(|e| e.detail.as_deref().unwrap_or("").starts_with("contract")),
        "the rolling apply must not add its own instance.migrate entry: {entries:?}"
    );
}
