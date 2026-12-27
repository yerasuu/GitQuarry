//! `gitquarry fsck --git` run as the real binary against a local bucket: a
//! repo whose packs are all there passes, one that lost a pack fails with
//! exit 1, and nothing in the bucket changes either way.

use gitquarry_core::app::AppContext;
use gitquarry_core::crypto::bootstrap;
use gitquarry_test_support::{Work, ctx, files_backend};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";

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
    config_on(dir, "redb")
}

fn config_on(dir: &Path, engine: &str) -> PathBuf {
    let config = dir.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = {engine:?}\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            dir.join("bucket").to_string_lossy()
        ),
    )
    .unwrap();
    config
}

fn fsck(config: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .args(["fsck", "--git"])
        .args(args)
        .env("GITQUARRY_CONFIG", config)
        .output()
        .unwrap()
}

#[tokio::test]
async fn reports_a_repo_that_lost_a_pack_and_passes_a_whole_one() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    {
        let ctx = instance(dir.path()).await;
        let good = ctx.create_repo("alice/good").await.unwrap().unwrap();
        let bad = ctx.create_repo("alice/bad").await.unwrap().unwrap();
        let work = Work::new().await;
        work.commit(&[("f.txt", "one\n")], "one").await;
        work.push(&good, "refs/heads/main").await;
        work.push(&bad, "refs/heads/main").await;
    }

    let out = fsck(&config, &["--repo", "alice/good"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    {
        let ctx = instance(dir.path()).await;
        let bad = ctx.resolve_repo("alice/bad").await.unwrap().unwrap();
        for pack in bad.remote.list_pack_names().await.unwrap() {
            bad.remote.delete_pack(&pack).await.unwrap();
        }
    }

    let out = fsck(&config, &["--repo", "alice/bad"]);
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    let all = fsck(&config, &[]);
    assert_eq!(all.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&all.stderr).contains("1 of 2 repo(s)"));
}

/// The bucket holds the ref and its object, but no clone gets either.
#[tokio::test]
async fn reports_a_ref_git_refuses_to_write() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    {
        let ctx = instance(dir.path()).await;
        let repo = ctx.create_repo("alice/odd").await.unwrap().unwrap();
        let work = Work::new().await;
        work.commit(&[("f.txt", "one\n")], "one").await;
        let blob = gitquarry_test_support::git(work.path(), &["rev-parse", "HEAD:f.txt"]).await;
        std::fs::write(work.git_dir().join("refs/heads/a-blob"), format!("{blob}\n")).unwrap();
        work.push(&repo, "refs/heads/main").await;
    }

    let out = fsck(&config, &["--repo", "alice/odd"]);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("refs/heads/a-blob"), "{stderr}");
}

#[tokio::test]
async fn refuses_apply_and_an_unknown_repo() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    drop(instance(dir.path()).await);
    assert!(!fsck(&config, &["--apply"]).status.success());
    assert!(!fsck(&config, &["--repo", "alice/none"]).status.success());
}

#[tokio::test]
async fn refuses_a_bogus_tmp_dir_and_a_bad_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    drop(instance(dir.path()).await);
    let out = fsck(&config, &["--tmp-dir", "/nonexistent/gq-fsck"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--tmp-dir"));
    assert!(!fsck(&config, &["--timeout", "0"]).status.success());
    assert!(!fsck(&config, &["--timeout", "soon"]).status.success());
}

#[tokio::test]
async fn honours_tmp_dir_and_a_generous_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let scratch = dir.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    {
        let ctx = instance(dir.path()).await;
        let repo = ctx.create_repo("alice/good").await.unwrap().unwrap();
        let work = Work::new().await;
        work.commit(&[("f.txt", "one\n")], "one").await;
        work.push(&repo, "refs/heads/main").await;
    }
    let tmp = scratch.to_string_lossy().into_owned();
    let out = fsck(&config, &["--tmp-dir", &tmp, "--timeout", "120"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0, "temp copy left behind");
}

/// A repack beside the check swaps the packs under it, and the rebuild then
/// lacks objects the bucket never lost. The `git` first in PATH stands in for
/// it: the pack is missing until the rebuild's first ref update.
#[tokio::test]
async fn a_repo_whose_packs_change_during_the_check_is_checked_again() {
    let dir = tempfile::tempdir().unwrap();
    // The `files` engine keeps each pack in its own file, which a script can move.
    let config = config_on(dir.path(), "files");
    let bucket = dir.path().join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let base = ctx(&dir.path().join("instance"));
    let backend = files_backend(&bucket);
    let cipher = bootstrap::get_or_create_cipher(backend.as_ref(), PASSPHRASE)
        .await
        .unwrap();
    let ctx = AppContext {
        backend,
        cipher: Arc::new(cipher),
        ..base
    };
    let repo = ctx.create_repo("alice/good").await.unwrap().unwrap();
    let work = Work::new().await;
    work.commit(&[("f.txt", "one\n")], "one").await;
    work.push(&repo, "refs/heads/main").await;

    let packs = bucket.join(format!("repos/{}/objects/pack", repo.uid));
    let away = dir.path().join("away");
    std::fs::rename(&packs, &away).unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let path = std::env::var("PATH").unwrap();
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in *' update-ref '*)\n  [ -d {away:?} ] && rmdir {packs:?} 2>/dev/null\n  \
         [ -d {away:?} ] && mv {away:?} {packs:?} ;;\nesac\nPATH={path:?} exec git \"$@\"\n"
    );
    std::fs::write(bin.join("git"), script).unwrap();
    std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_gitquarry"))
        .args(["fsck", "--git"])
        .env("GITQUARRY_CONFIG", &config)
        .env("PATH", format!("{}:{path}", bin.display()))
        .output()
        .unwrap();

    let log = String::from_utf8_lossy(&out.stderr);
    assert!(!away.exists(), "the packs never came back: {log}");
    assert!(out.status.success(), "{log}");
}
