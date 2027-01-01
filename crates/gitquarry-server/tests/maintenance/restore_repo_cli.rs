//! `gitquarry backup` and `gitquarry restore` run as the real binary: the
//! operator is told what the restored repo needs and the backup lacks, and what
//! becomes of the repos a snapshot holds as deleted.

use gitquarry_core::app::AppContext;
use gitquarry_core::backup::snapshot;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::domain::{repo, repo_redirect};
use gitquarry_core::migrations::{self, CONFIDENTIAL_READER_FLOOR};
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::{Cas, list_all_keys, settings};
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_i18n::Locale;
use gitquarry_mirror_external::publish::PublishMirror;
use gitquarry_test_support::{Work, account, ctx, store_publish_mirror};
use gitquarry_tracker::storage::issues::{IssueMeta, get_issue_unfiltered, put_issue};
use s3db::Entity;
use std::path::{Path, PathBuf};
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

fn write_config(dir: &Path) -> PathBuf {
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

/// The instance of [`write_config`].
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

#[tokio::test]
async fn restoring_a_repo_names_the_lfs_objects_the_backup_lacks() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    let oid = "ab".repeat(32);
    let uid = {
        let ctx = instance(dir.path()).await;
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

#[tokio::test]
async fn restoring_a_repo_over_newer_refs_needs_to_be_told_to() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    let replica = dir.path().join("replica");
    std::fs::create_dir(&replica).unwrap();
    let dest = format!("path:{}", replica.display());
    let work = Work::new().await;
    let old = work.commit(&[("a.txt", "one\n")], "one").await;
    let uid = {
        let ctx = instance(dir.path()).await;
        let made = repo::create(&ctx, "alice/proj", None, None, None, Visibility::Public).await;
        let repo = made.unwrap().unwrap();
        work.push(&repo, "refs/heads/main").await;
        repo.uid.to_string()
    };
    let out = gitquarry(&config, &["backup", "--dest", &dest]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let new = work.commit(&[("a.txt", "two\n")], "two").await;
    {
        let ctx = instance(dir.path()).await;
        let repo = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
        work.push(&repo, "refs/heads/main").await;
    }
    let main = async || {
        let ctx = instance(dir.path()).await;
        let repo = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
        repo.remote.get_manifest().await.unwrap().0.refs["refs/heads/main"].clone()
    };
    let restore = |more: &[&str]| {
        let args = [&["restore", "--repo", &uid, "--from", &dest], more].concat();
        let out = gitquarry(&config, &args);
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    };

    for (args, succeeds) in [(&[][..], true), (&["--apply"], false)] {
        let (ok, stderr) = restore(args);
        assert_eq!(ok, succeeds, "{stderr}");
        for says in ["  - refs/heads/main", "--overwrite-refs"] {
            assert!(stderr.contains(says), "{stderr}");
        }
        assert_eq!(main().await, new, "{args:?}");
    }

    let (ok, stderr) = restore(&["--apply", "--overwrite-refs"]);
    assert!(ok, "{stderr}");
    assert_eq!(main().await, old);
}

#[tokio::test]
async fn restoring_a_snapshot_with_git_data_over_newer_refs_needs_to_be_told_to() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    let work = Work::new().await;
    let old = work.commit(&[("a.txt", "one\n")], "one").await;
    let uid = {
        let ctx = instance(dir.path()).await;
        let made = repo::create(&ctx, "alice/proj", None, None, None, Visibility::Public).await;
        let repo = made.unwrap().unwrap();
        work.push(&repo, "refs/heads/main").await;
        repo.uid.to_string()
    };
    let out = gitquarry(&config, &["backup", "--dest", "self", "--snapshot-blobs"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let new = work.commit(&[("a.txt", "two\n")], "two").await;
    let id = {
        let ctx = instance(dir.path()).await;
        let repo = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
        work.push(&repo, "refs/heads/main").await;
        snapshot::list(&ctx.backend(), &ctx.cipher).await.unwrap()[0].id.clone()
    };
    let main = async || {
        let ctx = instance(dir.path()).await;
        let repo = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
        repo.remote.get_manifest().await.unwrap().0.refs["refs/heads/main"].clone()
    };

    for (more, succeeds, left) in [
        (&[][..], true, &new),
        (&["--apply"], false, &new),
        (&["--apply", "--overwrite-refs"], true, &old),
    ] {
        let out = gitquarry(&config, &[&["restore", &id, "--from", "self"], more].concat());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.success(), succeeds, "{more:?}: {stderr}");
        assert!(
            stderr.contains(&format!("  - alice/proj ({uid}): refs/heads/main")),
            "{stderr}"
        );
        assert_eq!(stderr.contains("--overwrite-refs"), left == &new, "{stderr}");
        assert_eq!(&main().await, left, "{more:?}");
    }
}

/// Repacked after the push, so the packs the snapshot holds are not the ones the
/// live refs need.
#[tokio::test]
async fn keeping_refs_restores_a_snapshot_around_a_repo_that_still_clones() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    let work = Work::new().await;
    work.commit(&[("a.txt", "one\n")], "one").await;
    let uid = {
        let ctx = instance(dir.path()).await;
        let made = repo::create(&ctx, "alice/proj", None, None, None, Visibility::Public).await;
        let repo = made.unwrap().unwrap();
        work.push(&repo, "refs/heads/main").await;
        repo.uid.to_string()
    };
    let out = gitquarry(&config, &["backup", "--dest", "self", "--snapshot-blobs"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let new = work.commit(&[("a.txt", "two\n")], "two").await;
    let id = {
        let ctx = instance(dir.path()).await;
        let repo = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
        work.push(&repo, "refs/heads/main").await;
        let (mut stored, etag) = repo.remote.get_repo_config().await.unwrap();
        stored.description = Some("changed since".to_string());
        let (backend, etag) = (ctx.backend(), etag.as_deref());
        let _ = settings::put_repo_config(backend.as_ref(), &uid, &stored, etag, &ctx.cipher)
            .await
            .unwrap();
        snapshot::list(&backend, &ctx.cipher).await.unwrap()[0].id.clone()
    };
    let out = gitquarry(&config, &["repack", "alice/proj", "--apply"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let restore = ["restore", &id, "--from", "self", "--apply"];
    let refused = gitquarry(&config, &restore);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success() && stderr.contains("--keep-refs"), "{stderr}");
    let out = gitquarry(&config, &[&restore[..], &["--keep-refs"]].concat());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("left as it is") && stderr.contains(&format!("  - alice/proj ({uid}): refs/heads/main")),
        "{stderr}"
    );

    // No local mirror of an earlier step: only what the bucket holds now.
    let ctx = AppContext {
        mirrors_root: dir.path().join("fresh-mirrors"),
        ..instance(dir.path()).await
    };
    let repo = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    assert_eq!(repo.remote.get_repo_config().await.unwrap().0.description, None);
    assert_eq!(repo.remote.list_pack_names().await.unwrap().len(), 1);
    let mirror = ctx.open_mirror(&repo).await.unwrap();
    let main = gitquarry_test_support::git(&mirror.path, &["rev-parse", "refs/heads/main"]).await;
    assert_eq!(main, new);
    assert!(gitquarry_core::git::objects_complete(&mirror.path, &new).await.unwrap());
}

#[tokio::test]
async fn a_dry_run_lists_the_repos_the_snapshot_holds_as_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    let mut uids = Vec::new();
    {
        let ctx = instance(dir.path()).await;
        for name in ["alice/undeleted", "alice/deleted"] {
            let repo = repo::create(&ctx, name, None, None, None, Visibility::Public)
                .await
                .unwrap()
                .unwrap();
            repo::delete(&ctx, &repo, name).await.unwrap();
            uids.push(repo.uid);
        }
    }
    let out = gitquarry(&config, &["backup", "--dest", "self"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let id = {
        let ctx = instance(dir.path()).await;
        let repo = ctx.resolve_repo("alice/undeleted").await.unwrap().unwrap();
        repo::restore(&ctx, &repo).await.unwrap();
        snapshot::list(&ctx.backend(), &ctx.cipher).await.unwrap()[0].id.clone()
    };

    let out = gitquarry(&config, &["restore", &id, "--from", "self"]);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    for line in [
        format!("alice/undeleted ({}): not deleted now, stays live", uids[0]),
        format!("alice/deleted ({}): deleted, with a new 30-day window", uids[1]),
    ] {
        assert!(stderr.contains(&line), "{line}: {stderr}");
    }
}

#[tokio::test]
async fn a_purged_repo_answers_under_its_former_name_once_restored() {
    former_name_after_restore(true).await;
}

/// Only a snapshot says which redirects there were at one moment.
#[tokio::test]
async fn a_former_name_restored_from_the_replica_alone_comes_with_a_warning() {
    former_name_after_restore(false).await;
}

async fn former_name_after_restore(snapshots: bool) {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    let replica = dir.path().join("replica");
    std::fs::create_dir(&replica).unwrap();
    let dest = format!("path:{}", replica.display());
    let uid = {
        let ctx = instance(dir.path()).await;
        let owner = OwnerRef::User(account(&ctx, "alice", None).await.uid);
        let made = repo::create(&ctx, "alice/old", None, Some(owner.clone()), None, Visibility::Public).await;
        let repo = made.unwrap().unwrap();
        repo::rename(&ctx, &repo, "alice/old", "alice/new", owner, None, Locale::En)
            .await
            .unwrap()
            .unwrap();
        repo.uid
    };
    let out = gitquarry(&config, &["backup", "--dest", &dest]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    {
        let ctx = instance(dir.path()).await;
        let repo = ctx.resolve_repo("alice/new").await.unwrap().unwrap();
        repo::delete(&ctx, &repo, "alice/new").await.unwrap();
        repo::purge(&ctx, &repo, "alice/new").await.unwrap();
    }

    if !snapshots {
        let backup = gitquarry_test_support::backend(&replica);
        let keys = list_all_keys(backup.as_ref(), ".conf/backups/").await.unwrap();
        assert!(!keys.is_empty());
        let _ = backup.delete_many(&keys).await.unwrap();
    }

    let restore = ["restore", "--repo", uid.as_str(), "--from", &dest, "--apply"];
    for args in [&restore[..], &["backfill-repo-index", "--apply"]] {
        let out = gitquarry(&config, args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        assert_eq!(stderr.contains("  - alice/old"), args[0] == "restore", "{stderr}");
        let warned = stderr.contains("had ended before it");
        assert_eq!(warned, args[0] == "restore" && !snapshots, "{stderr}");
    }

    let ctx = instance(dir.path()).await;
    let moved = repo_redirect::moved(&ctx, "alice/old").await.unwrap().unwrap();
    assert_eq!((moved.resolved.uid, moved.full_name.as_str()), (uid, "alice/new"));
}

#[tokio::test]
async fn the_issues_that_a_restore_keeps_confidential_are_named() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    let replica = dir.path().join("replica");
    std::fs::create_dir(&replica).unwrap();
    let dest = format!("path:{}", replica.display());
    let public = IssueMeta {
        number: 5,
        title: "Release job".to_string(),
        created_at: "2027-01-01T00:00:00Z".to_string(),
        ..IssueMeta::default()
    };
    let uid = {
        let ctx = instance(dir.path()).await;
        let made = repo::create(&ctx, "alice/proj", None, None, None, Visibility::Public).await;
        let repo = made.unwrap().unwrap();
        let _ = put_issue(ctx.backend().as_ref(), &ctx.cipher, &repo.uid, &public, None)
            .await
            .unwrap();
        repo.uid
    };
    let out = gitquarry(&config, &["backup", "--dest", &dest]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let id = {
        let ctx = instance(dir.path()).await;
        let live = ctx.backend();
        migrations::raise_reader_floor(live.as_ref(), &ctx.cipher, CONFIDENTIAL_READER_FLOOR)
            .await
            .unwrap();
        let (_, etag) = get_issue_unfiltered(live.as_ref(), &ctx.cipher, &uid, 5).await.unwrap();
        let marked = IssueMeta {
            confidential: true,
            ..public
        };
        let _ = put_issue(live.as_ref(), &ctx.cipher, &uid, &marked, etag.as_deref())
            .await
            .unwrap();
        let backup = gitquarry_test_support::backend(&replica);
        snapshot::list(&backup, &ctx.cipher).await.unwrap()[0].id.clone()
    };

    for which in [&["--repo", uid.as_str()][..], &[id.as_str()]] {
        for apply in [&[][..], &["--apply"]] {
            let args = [&["restore", "--from", &dest][..], which, apply].concat();
            let out = gitquarry(&config, &args);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {stderr}");
            let line = format!("issue 5 of repo {uid}: confidential now and public in the backup");
            assert!(stderr.contains(&line), "{args:?}: {stderr}");
        }
    }

    let ctx = instance(dir.path()).await;
    let found = get_issue_unfiltered(ctx.backend().as_ref(), &ctx.cipher, &uid, 5).await;
    assert!(found.unwrap().0.unwrap().confidential);
}

#[tokio::test]
async fn a_repo_that_a_restore_keeps_private_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    let replica = dir.path().join("replica");
    std::fs::create_dir(&replica).unwrap();
    let dest = format!("path:{}", replica.display());
    let uid = {
        let ctx = instance(dir.path()).await;
        let made = repo::create(&ctx, "alice/proj", None, None, None, Visibility::Public).await;
        made.unwrap().unwrap().uid
    };
    let out = gitquarry(&config, &["backup", "--dest", &dest]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let id = {
        let ctx = instance(dir.path()).await;
        let live = ctx.backend();
        let (mut stored, etag) = settings::get_repo_config(live.as_ref(), uid.as_str(), &ctx.cipher)
            .await
            .unwrap();
        stored.visibility = Visibility::Private;
        let _ = settings::put_repo_config(live.as_ref(), uid.as_str(), &stored, etag.as_deref(), &ctx.cipher)
            .await
            .unwrap();
        let backup = gitquarry_test_support::backend(&replica);
        snapshot::list(&backup, &ctx.cipher).await.unwrap()[0].id.clone()
    };

    for which in [&["--repo", uid.as_str()][..], &[id.as_str()]] {
        for apply in [&[][..], &["--apply"]] {
            let args = [&["restore", "--from", &dest][..], which, apply].concat();
            let out = gitquarry(&config, &args);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {stderr}");
            let line = format!("alice/proj ({uid}): private now and public in the backup: restored as private");
            assert!(stderr.contains(&line), "{args:?}: {stderr}");
        }
    }

    let ctx = instance(dir.path()).await;
    let (stored, _etag) = settings::get_repo_config(ctx.backend().as_ref(), uid.as_str(), &ctx.cipher)
        .await
        .unwrap();
    assert_eq!(stored.visibility, Visibility::Private);
}

#[tokio::test]
async fn restoring_a_snapshot_names_the_peers_it_keeps_closed() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    let peer = |access_level| Peer {
        name: "acme".to_string(),
        web_base_url: "https://acme.example".to_string(),
        access_level,
        ..Peer::default()
    };
    {
        let ctx = instance(dir.path()).await;
        let (backend, linked) = (ctx.backend(), peer(PeerAccessLevel::Full));
        let stored = linked.put(backend.as_ref(), &ctx.cipher, None).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
    }
    let out = gitquarry(&config, &["backup", "--dest", "self"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let id = {
        let ctx = instance(dir.path()).await;
        let backend = ctx.backend();
        let (_, etag) = Peer::get(backend.as_ref(), &ctx.cipher, "acme").await.unwrap();
        let lowered = peer(PeerAccessLevel::BrowseOnly);
        let stored = lowered.put(backend.as_ref(), &ctx.cipher, etag.as_deref()).await;
        assert_eq!(stored.unwrap(), Cas::Ok);
        snapshot::list(&backend, &ctx.cipher).await.unwrap()[0].id.clone()
    };

    for more in [&[][..], &["--apply"]] {
        let out = gitquarry(&config, &[&["restore", &id, "--from", "self"], more].concat());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        assert!(stderr.contains("  - acme: has a lower access level now"), "{stderr}");
    }
}
#[tokio::test]
async fn restoring_a_repo_names_the_publish_mirrors_it_turns_off() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    let replica = dir.path().join("replica");
    std::fs::create_dir(&replica).unwrap();
    let dest = format!("path:{}", replica.display());
    let mirror = PublishMirror {
        id: "m1".to_string(),
        label: "public copy".to_string(),
        enabled: true,
        ..PublishMirror::default()
    };
    let uid = {
        let ctx = instance(dir.path()).await;
        let made = repo::create(&ctx, "alice/proj", None, None, None, Visibility::Private).await;
        let uid = made.unwrap().unwrap().uid;
        store_publish_mirror(&ctx, &uid, "m1", &mirror).await;
        uid
    };
    let out = gitquarry(&config, &["backup", "--dest", &dest]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    {
        let ctx = instance(dir.path()).await;
        let key = format!("repos/{uid}/publish-mirrors/m1.json");
        assert_eq!(ctx.backend().delete(&key).await.unwrap().confirmed, 1);
    }

    for more in [&[][..], &["--apply"]] {
        let args = [&["restore", "--repo", uid.as_str(), "--from", &dest], more].concat();
        let out = gitquarry(&config, &args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        assert!(
            stderr.contains(&format!("  - public copy (m1) of repo {uid}: gone")) && stderr.contains("turned off"),
            "{stderr}"
        );
    }
}
