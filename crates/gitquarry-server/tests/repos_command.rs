//! `gitquarry repos` run as the real binary against a local bucket: a plan
//! writes nothing, `--apply` needs the plan's digest, and `purge` reaches
//! only soft-deleted repos and only with its explicit acknowledgement.

use gitquarry_core::app::AppContext;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::ctx;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";

/// Dropped before the binary runs: redb holds an exclusive lock.
async fn instance(dir: &Path) -> AppContext {
    let base = ctx(dir);
    let cipher = bootstrap::get_or_create_cipher(base.backend.as_ref(), PASSPHRASE)
        .await
        .unwrap();
    AppContext {
        cipher: Arc::new(cipher),
        ..base
    }
}

fn config(dir: &Path) -> PathBuf {
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            dir.join("bucket").to_string_lossy()
        ),
    )
    .unwrap();
    config
}

fn repos(config: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("repos")
        .args(args)
        .arg("--json")
        .env("GITQUARRY_CONFIG", config)
        .output()
        .unwrap()
}

fn json(out: &Output) -> Value {
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

/// Sorted: the command orders by uid, which is random.
fn names(list: &Value) -> Vec<&str> {
    let mut names: Vec<&str> = list["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    names
}

async fn bucket_with_three_repos() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let ctx = instance(dir.path()).await;
    for name in ["alice/a", "alice/b", "bob/c"] {
        gitquarry_core::domain::repo::create(&ctx, name, None, None, None, Visibility::Public)
            .await
            .unwrap()
            .unwrap();
    }
    drop(ctx);
    (dir, config)
}

#[tokio::test]
async fn archives_only_with_the_digest_of_the_plan() {
    let (_dir, config) = bucket_with_three_repos().await;

    let list = json(&repos(&config, &["list", "--namespace", "alice"]));
    assert_eq!(names(&list), ["alice/a", "alice/b"]);

    let plan = json(&repos(&config, &["archive", "--name", "alice/*"]));
    assert_eq!(plan["applied"], false);
    let digest = plan["plan_digest"].as_str().unwrap().to_string();
    assert_eq!(plan["items"].as_array().unwrap().len(), 2);
    let unchanged = json(&repos(&config, &["list", "--archived"]));
    assert!(names(&unchanged).is_empty());

    assert!(
        !repos(&config, &["archive", "--name", "alice/*", "--apply"])
            .status
            .success()
    );
    let wrong = repos(
        &config,
        &[
            "archive",
            "--name",
            "alice/*",
            "--apply",
            "--plan-digest",
            &"0".repeat(64),
        ],
    );
    assert!(!wrong.status.success());
    assert!(names(&json(&repos(&config, &["list", "--archived"]))).is_empty());

    let done = json(&repos(
        &config,
        &["archive", "--name", "alice/*", "--apply", "--plan-digest", &digest],
    ));
    assert_eq!(done["results"].as_array().unwrap().len(), 2);
    assert_eq!(
        names(&json(&repos(&config, &["list", "--archived"]))),
        ["alice/a", "alice/b"]
    );
}

#[tokio::test]
async fn purge_reaches_only_soft_deleted_repos_and_needs_its_acknowledgement() {
    let (_dir, config) = bucket_with_three_repos().await;

    let plan = json(&repos(&config, &["delete", "--name", "bob/c"]));
    let digest = plan["plan_digest"].as_str().unwrap();
    json(&repos(
        &config,
        &["delete", "--name", "bob/c", "--apply", "--plan-digest", digest],
    ));

    // A selector naming a live repo still matches nothing live.
    let live_only = json(&repos(&config, &["purge", "--name", "alice/*"]));
    assert!(names(&live_only).is_empty());
    assert!(!repos(&config, &["purge", "--not-deleted"]).status.success());

    let plan = json(&repos(&config, &["purge"]));
    assert_eq!(names(&plan), ["bob/c"]);
    let digest = plan["plan_digest"].as_str().unwrap();

    let no_ack = repos(&config, &["purge", "--apply", "--plan-digest", digest]);
    assert!(!no_ack.status.success());
    let no_digest = repos(&config, &["purge", "--apply", "--i-understand-purge"]);
    assert!(!no_digest.status.success());
    let wrong = repos(
        &config,
        &[
            "purge",
            "--apply",
            "--plan-digest",
            &"0".repeat(64),
            "--i-understand-purge",
        ],
    );
    assert!(!wrong.status.success());
    assert_eq!(names(&json(&repos(&config, &["list", "--deleted"]))), ["bob/c"]);

    let done = json(&repos(
        &config,
        &["purge", "--apply", "--plan-digest", digest, "--i-understand-purge"],
    ));
    assert_eq!(done["results"][0]["result"], "purged");
    assert_eq!(names(&json(&repos(&config, &["list"]))), ["alice/a", "alice/b"]);
}
