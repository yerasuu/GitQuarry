//! `gitquarry backup` and `gitquarry restore --repo` run as the real binary:
//! the operator is told what the restored repo needs and the backup lacks.

use gitquarry_core::app::AppContext;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::{Work, ctx};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";

fn gitquarry(config: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .args(args)
        .env("GITQUARRY_CONFIG", config)
        .output()
        .unwrap()
}

#[tokio::test]
async fn restoring_a_repo_names_the_lfs_objects_the_backup_lacks() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = \"redb\"\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            dir.path().join("bucket").to_string_lossy()
        ),
    )
    .unwrap();
    let oid = "ab".repeat(32);
    // Dropped before the binary runs: redb holds an exclusive lock.
    let uid = {
        let base = ctx(dir.path());
        let cipher = bootstrap::get_or_create_cipher(base.backend.as_ref(), PASSPHRASE)
            .await
            .unwrap();
        let ctx = AppContext {
            cipher: Arc::new(cipher),
            ..base
        };
        let repo = repo::create(&ctx, "alice/big", None, None, None, Visibility::Public)
            .await
            .unwrap()
            .unwrap();
        let work = Work::new().await;
        let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 4\n");
        work.commit(&[("big.bin", &pointer)], "one").await;
        work.push(&repo, "refs/heads/main").await;
        repo.uid.to_string()
    };
    let replica = dir.path().join("replica");
    std::fs::create_dir(&replica).unwrap();
    let dest = format!("path:{}", replica.display());

    let out = gitquarry(&config, &["backup", "--dest", &dest]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let out = gitquarry(&config, &["restore", "--repo", &uid, "--from", &dest, "--apply"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains(&format!("repos/{uid}/lfs/{oid}")), "{stderr}");
}
