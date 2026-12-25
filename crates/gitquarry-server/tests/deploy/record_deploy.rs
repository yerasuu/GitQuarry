//! `gitquarry record-deploy` run as the real binary against a local bucket.
//! `deploy_bluegreen.rs` covers what `deploy.sh` records with it.

use gitquarry_core::storage::audit::{AuditEntry, list_recent};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const SECRET: &str = "ghp_secret-marker-41f7";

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

/// [`empty_bucket`] as a server leaves it on its first start.
async fn started_bucket(dir: &Path) -> (PathBuf, PathBuf) {
    let (config, bucket) = empty_bucket(dir);
    let backend = gitquarry_test_support::backend(&bucket);
    gitquarry_core::crypto::bootstrap::get_or_create_cipher(backend.as_ref(), "hunter2")
        .await
        .unwrap();
    (config, bucket)
}

fn record(config: &Path, args: &[&str]) -> Output {
    record_as(config, "deploy-runner", args)
}

fn record_as(config: &Path, actor: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .arg("record-deploy")
        .args(args)
        .env("GITQUARRY_CONFIG", config)
        .env("GITQUARRY_ACTOR", actor)
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

/// Opens the bucket, so call it only once no child process is left: redb
/// takes an exclusive lock.
async fn entries(bucket: &Path) -> Vec<AuditEntry> {
    let backend = gitquarry_test_support::backend(bucket);
    let cipher = gitquarry_core::crypto::bootstrap::get_or_create_cipher(backend.as_ref(), "hunter2")
        .await
        .unwrap();
    list_recent(&backend, &cipher).await.unwrap()
}

#[tokio::test]
async fn a_deploy_and_its_rollback_enter_the_audit_trail() {
    let dir = tempfile::tempdir().unwrap();
    let (config, bucket) = started_bucket(dir.path()).await;

    let deploy = "--action deploy --result rolled-back --tag v1.1.0 --previous v1.0.0 --approved-by alice --digest";
    let mut args: Vec<&str> = deploy.split(' ').collect();
    args.push(DIGEST);
    for args in [
        args,
        "--action rollback --result ok --tag v1.0.0 --previous v1.1.0"
            .split(' ')
            .collect(),
    ] {
        let out = record(&config, &args);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    let entries = entries(&bucket).await;
    let found: Vec<_> = entries
        .iter()
        .map(|e| {
            (
                e.actor.as_str(),
                e.action.as_str(),
                e.target.as_str(),
                e.detail.as_deref().unwrap(),
            )
        })
        .collect();
    let detail = format!("result=rolled-back previous=v1.0.0 digest={DIGEST} approved_by=alice");
    assert_eq!(
        found,
        [
            (
                "deploy-runner",
                "server.rollback",
                "v1.0.0",
                "result=ok previous=v1.1.0"
            ),
            ("deploy-runner", "server.deploy", "v1.1.0", detail.as_str()),
        ]
    );
}

#[tokio::test]
async fn the_actor_enters_the_trail_as_one_short_line() {
    let dir = tempfile::tempdir().unwrap();
    let (config, bucket) = started_bucket(dir.path()).await;
    let args: Vec<&str> = "--action deploy --result ok --tag v1.1.0 --previous v1.0.0"
        .split(' ')
        .collect();
    let long = "ñ".repeat(500);
    for actor in [" ana\nroot\u{1b}[2J ", &long, " \n"] {
        let out = record_as(&config, actor, &args);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    let mut actors: Vec<_> = entries(&bucket).await.into_iter().map(|e| e.actor).collect();
    actors.sort();
    assert_eq!(actors, ["ana?root?[2J", "operator", &"ñ".repeat(128)]);
}

/// A miswired deploy script must not be able to put a credential in the
/// trail or, through the error, in its own log.
#[tokio::test]
async fn a_value_outside_the_grammar_is_refused_and_not_echoed() {
    let dir = tempfile::tempdir().unwrap();
    let (config, bucket) = started_bucket(dir.path()).await;
    let good = [
        ("--action", "deploy"),
        ("--result", "ok"),
        ("--tag", "v1.1.0"),
        ("--previous", "v1.0.0"),
        ("--digest", DIGEST),
        ("--approved-by", "alice"),
    ];

    for (broken, _) in good {
        let bad = format!("{SECRET} x");
        let args: Vec<&str> = good
            .iter()
            .flat_map(|&(name, value)| [name, if name == broken { bad.as_str() } else { value }])
            .collect();
        let out = record(&config, &args);
        assert!(!out.status.success(), "{broken} took a free-form value");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!text.contains(SECRET), "{broken} echoed its value:\n{text}");
    }
    for args in [&["--action", "deploy"][..], &[SECRET]] {
        let out = record(&config, args);
        assert!(!out.status.success(), "{args:?}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains(SECRET));
    }

    assert!(entries(&bucket).await.is_empty());
}
