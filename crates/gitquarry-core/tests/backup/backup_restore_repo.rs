//! `backup::restore_repo`: one purged repo back from a real backup run.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::backup::dest::Source;
use gitquarry_core::backup::inventory::Selection;
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Outcome, Trigger};
use gitquarry_core::backup::restore_repo::{EntitySource, Mode, RefsDiffer, RepoRestoreReport, restore_repo};
use gitquarry_core::backup::schedule::{self, Overrides};
use gitquarry_core::backup::snapshot::{self, SnapshotManifest};
use gitquarry_core::crypto::{Cipher, CompressionStrategy};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::remote::{
    AssetMeta, Manifest, PACK_CATALOG_FORMAT, PackCatalog, ReleaseMeta, UnsupportedPackCatalog,
};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{self, Backend, Cas, get_json, list_all_keys, put_json};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Work, account, backend, git, no_kept_objects};
use gitquarry_tracker::storage::issue_links::{self, IssueLink, MergeLink};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

async fn read(b: &Arc<dyn Backend>, key: &str) -> Option<Vec<u8>> {
    let (bytes, etag) = b.get(key).await.unwrap();
    etag.map(|_| bytes)
}

fn mode(dry_run: bool) -> Mode {
    if dry_run { Mode::DryRun } else { Mode::Apply }
}

#[tokio::test]
async fn a_purged_repo_comes_back_from_the_replica_and_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let live = ctx.backend();
    // The test cipher is derived directly, so the bucket has no real
    // encryption config; a replica only needs one to exist and match.
    let _ = live
        .put_cas(".conf/encryption.json", b"{\"salt\":\"test\"}".to_vec(), None)
        .await
        .unwrap();

    let resolved = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    let head = work.commit(&[("README.md", "hello\n")], "first").await;
    work.push(&resolved, "refs/heads/main").await;
    let uid = resolved.uid.clone();
    let prefix = format!("repos/{uid}/");
    let link = IssueLink::default();
    assert!(
        issue_links::add_related(live.as_ref(), &ctx.cipher, &uid, 2, 1, &link)
            .await
            .unwrap()
    );
    let closing = MergeLink {
        closes: true,
        ..MergeLink::default()
    };
    assert!(
        issue_links::set_merge_link(live.as_ref(), &ctx.cipher, &uid, (4, 2), &closing)
            .await
            .unwrap()
    );

    // Soft-deleted before the backup, as a repo is during its grace window,
    // so the backed-up config carries `deleted_at`.
    repo::delete(&ctx, &resolved, "team/proj").await.unwrap();
    let source = Source {
        bucket_name: &ctx.bucket,
        backend: &live,
        cipher: &ctx.cipher,
        config_path: &ctx.config_path,
    };
    let dest = format!("path:{}", backup_dir.path().display());
    let run = schedule::run_for(
        &source,
        Trigger::Cli,
        Overrides {
            dest: Some(&dest),
            ..Overrides::default()
        },
        no_kept_objects,
    )
    .await
    .unwrap();
    assert_eq!(run.outcome, Outcome::Ok, "backup failed: {:?}", run.error);
    let snapshot_id = run.snapshot_id.clone().expect("the run took a snapshot");

    repo::purge(&ctx, &resolved, "team/proj").await.unwrap();
    assert!(list_all_keys(live.as_ref(), &prefix).await.unwrap().is_empty());

    let backup = backend(backup_dir.path());
    let dry = restore_repo(&backup, &live, &ctx.cipher, &uid, None, Mode::DryRun)
        .await
        .unwrap();
    assert_eq!(dry.entities_from, EntitySource::Snapshot(snapshot_id));
    assert!(dry.replica_objects >= 2, "pack and index: {dry:?}");
    assert!(dry.entity_objects >= 1, "config.json: {dry:?}");
    assert!(dry.refs_restored && dry.undeleted && dry.failures.is_empty(), "{dry:?}");
    assert!(
        list_all_keys(live.as_ref(), &prefix).await.unwrap().is_empty(),
        "a dry run must not write"
    );

    let applied = restore_repo(&backup, &live, &ctx.cipher, &uid, None, Mode::Apply)
        .await
        .unwrap();
    assert!(applied.failures.is_empty(), "{applied:?}");
    assert_eq!(applied.replica_objects, dry.replica_objects);
    assert_eq!(applied.entity_objects, dry.entity_objects);
    assert!(applied.refs_restored);

    let refs = format!("{prefix}refs.json");
    assert_eq!(read(&live, &refs).await, read(&backup, &refs).await);
    let (config, etag) = storage::settings::get_repo_config(live.as_ref(), uid.as_str(), &ctx.cipher)
        .await
        .unwrap();
    assert!(etag.is_some());
    assert_eq!(config.full_name, "team/proj");
    assert!(config.deleted_at.is_none(), "a restored repo must serve again");
    assert_eq!(issue_links::list_related(live.as_ref(), &uid).await.unwrap(), [(1, 2)]);
    let merge_links = issue_links::merge_links_closing(live.as_ref(), &ctx.cipher, &uid, &[(4, 2)])
        .await
        .unwrap();
    assert_eq!(merge_links.into_iter().collect::<Vec<_>>(), [((4, 2), true)]);
    // Removing it opens it first.
    assert!(
        issue_links::remove_related(live.as_ref(), &ctx.cipher, &uid, 1, 2)
            .await
            .unwrap()
    );

    let restored = ResolvedRepo {
        remote: ctx.remote_for_uid(&uid),
        uid,
    };
    let mirror = ctx.open_mirror(&restored).await.unwrap();
    assert_eq!(git(&mirror.path, &["rev-parse", "refs/heads/main"]).await, head);
}

#[tokio::test]
async fn a_backup_of_another_bucket_is_refused_before_writing() {
    let live_dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    let live = backend(live_dir.path());
    let backup = backend(backup_dir.path());
    let _ = live
        .put_cas(".conf/encryption.json", b"{\"salt\":\"live\"}".to_vec(), None)
        .await
        .unwrap();
    let _ = backup
        .put_cas(".conf/encryption.json", b"{\"salt\":\"other\"}".to_vec(), None)
        .await
        .unwrap();
    let uid = gitquarry_core::validate::validate_repo_uid("0123456789abcdef0123456789abcdef").unwrap();

    let err = restore_repo(
        &backup,
        &live,
        &gitquarry_test_support::cipher(),
        &uid,
        None,
        Mode::Apply,
    )
    .await
    .expect_err("a replica of another bucket can't be opened here");
    assert!(format!("{err:#}").contains("same .conf/encryption.json"), "{err:#}");
    assert!(list_all_keys(live.as_ref(), "repos/").await.unwrap().is_empty());
}

/// Printable but incompressible enough (xorshift, 64 symbols) that git's
/// zlib can't shrink a few MiB of it under the 1 MiB inline cut-off.
fn noise(len: usize) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            char::from(ALPHABET[(state % 64) as usize])
        })
        .collect()
}

/// A repo backed up and then purged; the tempdirs live as long as it does.
struct Purged {
    _live_dir: tempfile::TempDir,
    _backup_dir: tempfile::TempDir,
    ctx: AppContext,
    live: Arc<dyn Backend>,
    backup: Arc<dyn Backend>,
    uid: Uid,
}

fn catalog(format: u32) -> PackCatalog {
    PackCatalog {
        format,
        generation: 1,
        packs: Vec::new(),
        retired: Vec::new(),
    }
}

/// One repo pushed with `content` in a file and given a pack catalog, backed
/// up, then purged.
async fn purged_repo_with(content: &str) -> Purged {
    let dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let live = ctx.backend();
    let _ = live
        .put_cas(".conf/encryption.json", b"{\"salt\":\"test\"}".to_vec(), None)
        .await
        .unwrap();
    let resolved = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("data.txt", content)], "first").await;
    work.push(&resolved, "refs/heads/main").await;
    let catalog_key = format!("repos/{}/packs.json", resolved.uid);
    let written = put_json(
        live.as_ref(),
        &catalog_key,
        &catalog(PACK_CATALOG_FORMAT),
        None,
        &ctx.cipher,
    )
    .await
    .unwrap();
    assert!(matches!(written, Cas::Ok));
    repo::delete(&ctx, &resolved, "team/proj").await.unwrap();
    let source = Source {
        bucket_name: &ctx.bucket,
        backend: &live,
        cipher: &ctx.cipher,
        config_path: &ctx.config_path,
    };
    let dest = format!("path:{}", backup_dir.path().display());
    let run = schedule::run_for(
        &source,
        Trigger::Cli,
        Overrides {
            dest: Some(&dest),
            ..Overrides::default()
        },
        no_kept_objects,
    )
    .await
    .unwrap();
    assert_eq!(run.outcome, Outcome::Ok, "backup failed: {:?}", run.error);
    repo::purge(&ctx, &resolved, "team/proj").await.unwrap();
    Purged {
        backup: backend(backup_dir.path()),
        _live_dir: dir,
        _backup_dir: backup_dir,
        ctx,
        live,
        uid: resolved.uid,
    }
}

async fn a_corrupt_replica_pack_is_refused(content: &str, min_pack_bytes: usize, dry_run: bool) {
    let Purged {
        ctx, live, backup, uid, ..
    } = &purged_repo_with(content).await;
    let prefix = format!("repos/{uid}/");
    let pack = list_all_keys(backup.as_ref(), &prefix)
        .await
        .unwrap()
        .into_iter()
        .find(|key| key.ends_with(".pack"))
        .expect("the replica holds the pack");
    let (mut sealed, etag) = backup.get(&pack).await.unwrap();
    assert!(sealed.len() >= min_pack_bytes, "pack is {} bytes", sealed.len());
    let last = sealed.len() - 1;
    sealed[last] ^= 0x01;
    let _ = backup.put_cas(&pack, sealed, etag.as_deref()).await.unwrap();

    let report = restore_repo(backup, live, &ctx.cipher, uid, None, mode(dry_run))
        .await
        .unwrap();
    assert!(!report.refs_restored, "{report:?}");
    assert_eq!(report.failures.len(), 1, "{report:?}");
    assert!(report.failures[0].starts_with(&format!("{pack}: ")), "{report:?}");
    assert!(report.failures[0].contains("couldn't decrypt"), "{report:?}");
    assert!(read(live, &format!("{prefix}refs.json")).await.is_none());
    assert!(
        read(live, &format!("{prefix}packs.json")).await.is_none(),
        "the catalog waits for the packs, like refs.json"
    );
    assert!(
        read(live, &pack).await.is_none(),
        "a pack that doesn't open is never written"
    );
}

#[tokio::test]
async fn a_small_corrupt_replica_pack_fails_the_restore_without_refs() {
    a_corrupt_replica_pack_is_refused("hello\n", 0, false).await;
}

#[tokio::test]
async fn a_large_corrupt_replica_pack_fails_the_restore_without_refs() {
    a_corrupt_replica_pack_is_refused(&noise(3 << 20), (1 << 20) + 1, false).await;
}

#[tokio::test]
async fn a_dry_run_reports_a_small_corrupt_replica_pack_and_writes_nothing() {
    a_corrupt_replica_pack_is_refused("hello\n", 0, true).await;
}

#[tokio::test]
async fn a_dry_run_reports_a_large_corrupt_replica_pack_and_writes_nothing() {
    a_corrupt_replica_pack_is_refused(&noise(3 << 20), (1 << 20) + 1, true).await;
}

/// Every `.pack` that is there counts, so one alone would break a live repo
/// whose refs are left as they are.
#[tokio::test]
async fn a_replica_pack_whose_idx_is_corrupt_is_not_restored() {
    let Purged {
        ctx, live, backup, uid, ..
    } = &purged_repo_with("hello\n").await;
    let prefix = format!("repos/{uid}/objects/pack/");
    let stored = list_all_keys(backup.as_ref(), &prefix).await.unwrap();
    let idx = stored.iter().find(|key| key.ends_with(".idx")).unwrap();
    let (mut sealed, etag) = backup.get(idx).await.unwrap();
    *sealed.last_mut().unwrap() ^= 0x01;
    let _ = backup.put_cas(idx, sealed, etag.as_deref()).await.unwrap();

    for mode in [Mode::DryRun, Mode::Apply] {
        let report = restore_repo(backup, live, &ctx.cipher, uid, None, mode).await.unwrap();
        assert!(!report.refs_restored, "{report:?}");
        assert_eq!(report.failures.len(), 2, "{report:?}");
    }
    let written = list_all_keys(live.as_ref(), &prefix).await.unwrap();
    assert_eq!(written, Vec::<String>::new());
}

#[tokio::test]
async fn a_large_clean_replica_pack_restores() {
    let Purged {
        ctx, live, backup, uid, ..
    } = &purged_repo_with(&noise(3 << 20)).await;
    let report = restore_repo(backup, live, &ctx.cipher, uid, None, Mode::Apply)
        .await
        .unwrap();
    assert!(report.failures.is_empty() && report.refs_restored, "{report:?}");
    assert!(report.replica_bytes > 1 << 20, "{report:?}");
    let prefix = format!("repos/{uid}/");
    let catalog_key = format!("{prefix}packs.json");
    assert!(read(live, &catalog_key).await.is_some());
    for key in [format!("{prefix}refs.json"), catalog_key] {
        assert_eq!(read(live, &key).await, read(backup, &key).await, "{key}");
    }
    let restored = ResolvedRepo {
        remote: ctx.remote_for_uid(uid),
        uid: uid.clone(),
    };
    let mirror = ctx.open_mirror(&restored).await.unwrap();
    let content = git(&mirror.path, &["show", "refs/heads/main:data.txt"]).await;
    assert!(content == noise(3 << 20), "not the content that was pushed");
}

#[tokio::test]
async fn a_catalog_of_an_unknown_format_is_refused_before_writing() {
    let Purged {
        ctx, live, backup, uid, ..
    } = &purged_repo_with("hello\n").await;
    let prefix = format!("repos/{uid}/");
    let catalog_key = format!("{prefix}packs.json");
    let (_, etag) = backup.get(&catalog_key).await.unwrap();
    let written = put_json(
        backup.as_ref(),
        &catalog_key,
        &catalog(PACK_CATALOG_FORMAT + 1),
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    assert!(matches!(written, Cas::Ok));

    let err = restore_repo(backup, live, &ctx.cipher, uid, None, Mode::Apply)
        .await
        .expect_err("a catalog this binary can't read is not restored");
    assert!(err.downcast_ref::<UnsupportedPackCatalog>().is_some(), "{err:#}");
    assert!(list_all_keys(live.as_ref(), &prefix).await.unwrap().is_empty());
}

/// An LFS object at its own key, sealed the way an upload seals it.
async fn put_lfs(b: &Arc<dyn Backend>, cipher: &Cipher, uid: &Uid, oid: &str, content: &[u8]) -> String {
    let key = format!("repos/{uid}/lfs/{oid}");
    let dir = tempfile::tempdir().unwrap();
    let (plain, sealed) = (dir.path().join("plain"), dir.path().join("sealed"));
    std::fs::write(&plain, content).unwrap();
    cipher.seal_stream(&key, &plain, &sealed).await.unwrap();
    b.put_stream(&key, &sealed).await.unwrap();
    key
}

fn oid_of(content: &[u8]) -> String {
    Sha256::digest(content).iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn an_intact_live_lfs_object_is_never_overwritten() {
    let Purged {
        ctx, live, backup, uid, ..
    } = &purged_repo_with("hello\n").await;
    let oid = oid_of(b"the real content");
    put_lfs(backup, &ctx.cipher, uid, &oid, b"sealed, but not what the oid says").await;
    let key = put_lfs(live, &ctx.cipher, uid, &oid, b"the real content").await;
    let before = read(live, &key).await;

    let report = restore_repo(backup, live, &ctx.cipher, uid, None, Mode::Apply)
        .await
        .unwrap();

    assert!(report.failures.is_empty() && report.refs_restored, "{report:?}");
    assert!(read(live, &key).await == before, "the live object was rewritten");
}

#[tokio::test]
async fn a_replica_lfs_object_that_is_not_its_oid_is_not_restored() {
    let Purged {
        ctx, live, backup, uid, ..
    } = &purged_repo_with("hello\n").await;
    let key = put_lfs(
        backup,
        &ctx.cipher,
        uid,
        &oid_of(b"the real content"),
        b"something else",
    )
    .await;

    let report = restore_repo(backup, live, &ctx.cipher, uid, None, Mode::Apply)
        .await
        .unwrap();

    assert!(report.failures[0].starts_with(&format!("{key}: ")), "{report:?}");
    assert!(!report.refs_restored, "{report:?}");
    assert!(read(live, &key).await.is_none());
}

#[tokio::test]
async fn a_damaged_live_lfs_object_is_replaced_by_the_replicas() {
    let Purged {
        ctx, live, backup, uid, ..
    } = &purged_repo_with("hello\n").await;
    let oid = oid_of(b"the real content");
    let key = put_lfs(backup, &ctx.cipher, uid, &oid, b"the real content").await;
    put_lfs(live, &ctx.cipher, uid, &oid, b"damaged").await;

    let report = restore_repo(backup, live, &ctx.cipher, uid, None, Mode::Apply)
        .await
        .unwrap();

    assert!(report.failures.is_empty(), "{report:?}");
    assert!(read(live, &key).await == read(backup, &key).await);
}

fn pointer(oid: &str, size: usize) -> String {
    format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {size}\n")
}

fn asset(object: &str) -> AssetMeta {
    AssetMeta {
        filename: "tool.tgz".to_string(),
        size: 4,
        sha256: oid_of(b"tool"),
        uploaded_at: String::new(),
        uploaded_by: "alice".to_string(),
        signature: None,
        signature_verified: false,
        object: Some(object.to_string()),
    }
}

#[tokio::test]
async fn what_the_repo_names_and_nobody_holds_is_reported_and_does_not_stop_the_restore() {
    let lost = oid_of(b"lost");
    let Purged {
        ctx, live, backup, uid, ..
    } = &purged_repo_with(&pointer(&lost, 4)).await;
    let assets = format!("repos/{uid}/releases/v1/assets");
    let release = ReleaseMeta {
        tag: "v1".to_string(),
        assets: vec![asset("only-live"), asset("gone")],
        ..Default::default()
    };
    let _ = live
        .put_cas(&format!("{assets}/only-live"), b"unused".to_vec(), None)
        .await
        .unwrap();
    let key = format!("repos/{uid}/releases/v1/meta.json");
    let _ = put_json(backup.as_ref(), &key, &release, None, &ctx.cipher)
        .await
        .unwrap();

    for dry_run in [true, false] {
        let report = restore_repo(backup, live, &ctx.cipher, uid, None, mode(dry_run))
            .await
            .unwrap();
        assert!(report.failures.is_empty() && report.refs_restored, "{report:?}");
        assert!(report.unchecked.is_empty(), "{report:?}");
        assert_eq!(
            report.missing,
            [
                format!("{assets}/gone (tool.tgz of release v1)"),
                format!("repos/{uid}/lfs/{lost}")
            ]
        );
    }
}

#[tokio::test]
async fn an_lfs_object_that_is_only_live_is_not_missing() {
    let oid = oid_of(b"in live");
    let Purged {
        ctx, live, backup, uid, ..
    } = &purged_repo_with(&pointer(&oid, 7)).await;
    put_lfs(live, &ctx.cipher, uid, &oid, b"in live").await;

    let report = restore_repo(backup, live, &ctx.cipher, uid, None, Mode::Apply)
        .await
        .unwrap();

    assert!(report.missing.is_empty() && report.unchecked.is_empty(), "{report:?}");
}

#[tokio::test]
async fn a_replica_without_the_packs_its_refs_need_says_it_could_not_be_checked() {
    let Purged {
        ctx, live, backup, uid, ..
    } = &purged_repo_with("hello\n").await;
    let packs = list_all_keys(backup.as_ref(), &format!("repos/{uid}/objects/pack/"))
        .await
        .unwrap();
    let _ = backup.delete_many(&packs).await.unwrap();

    let report = restore_repo(backup, live, &ctx.cipher, uid, None, Mode::DryRun)
        .await
        .unwrap();

    assert_eq!(report.unchecked.len(), 1, "{report:?}");
}

/// A second snapshot `id` with the repo's config from the only one there is,
/// marked incomplete. Returns the id of the first.
async fn add_incomplete_snapshot(purged: &Purged, id: &str) -> String {
    let Purged { ctx, backup, uid, .. } = purged;
    let first = snapshot::list(backup, &ctx.cipher).await.unwrap().remove(0);
    assert!(first.complete);
    let key = |id: &str| format!(".conf/backups/{id}/repos/{uid}/.conf/config.json");
    let sealed = read(backup, &key(&first.id)).await.unwrap();
    let plain = ctx.cipher.open(&key(&first.id), &sealed).unwrap();
    let resealed = ctx.cipher.seal(&key(id), &plain, CompressionStrategy::None).unwrap();
    let _ = backup.put_cas(&key(id), resealed, None).await.unwrap();
    let manifest = SnapshotManifest {
        id: id.to_string(),
        complete: false,
        ..Default::default()
    };
    let _ = put_json(
        backup.as_ref(),
        &format!(".conf/backups/.manifests/{id}.json"),
        &manifest,
        None,
        &ctx.cipher,
    )
    .await
    .unwrap();
    first.id
}

#[tokio::test]
async fn a_complete_snapshot_is_preferred_to_a_newer_incomplete_one() {
    let purged = purged_repo_with("hello\n").await;
    let complete = add_incomplete_snapshot(&purged, "99990101T000000Z").await;
    let Purged {
        ctx, live, backup, uid, ..
    } = &purged;

    let report = restore_repo(backup, live, &ctx.cipher, uid, None, Mode::DryRun)
        .await
        .unwrap();

    assert_eq!(report.entities_from, EntitySource::Snapshot(complete));
}

#[tokio::test]
async fn a_restore_says_when_its_snapshot_is_incomplete() {
    let purged = purged_repo_with("hello\n").await;
    let newer = "99990101T000000Z";
    let complete = add_incomplete_snapshot(&purged, newer).await;
    let Purged {
        ctx, live, backup, uid, ..
    } = &purged;

    let chosen = restore_repo(backup, live, &ctx.cipher, uid, None, Mode::DryRun)
        .await
        .unwrap();
    assert!(!chosen.snapshot_incomplete);
    assert_eq!(chosen.passed_over, [newer]);

    let asked = restore_repo(backup, live, &ctx.cipher, uid, Some(newer), Mode::DryRun)
        .await
        .unwrap();
    assert!(asked.snapshot_incomplete);

    let _ = backup
        .delete(&format!(".conf/backups/.manifests/{complete}.json"))
        .await
        .unwrap();
    let only = restore_repo(backup, live, &ctx.cipher, uid, None, Mode::DryRun)
        .await
        .unwrap();
    assert_eq!(only.entities_from, EntitySource::Snapshot(newer.to_string()));
    assert!(only.snapshot_incomplete && only.passed_over.is_empty(), "{only:?}");
}

fn refs(refs: &[(&str, &str)]) -> Manifest {
    Manifest {
        refs: refs
            .iter()
            .map(|(name, sha)| (name.to_string(), sha.to_string()))
            .collect(),
        head: Some("refs/heads/main".to_string()),
    }
}

async fn put_refs(b: &dyn Backend, cipher: &Cipher, uid: &Uid, manifest: &Manifest) {
    let key = format!("repos/{uid}/refs.json");
    let (_, etag) = b.get(&key).await.unwrap();
    let written = put_json(b, &key, manifest, etag.as_deref(), cipher).await.unwrap();
    assert_eq!(written, Cas::Ok);
}

/// The live bucket, where a push lands as the restore writes the repo config.
#[derive(Debug)]
struct PushedTo {
    inner: Arc<dyn Backend>,
    cipher: Arc<Cipher>,
    uid: Uid,
    pushed: Manifest,
    armed: AtomicBool,
}

#[async_trait::async_trait]
impl Backend for PushedTo {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        if key.ends_with("/.conf/config.json") && self.armed.swap(false, Ordering::SeqCst) {
            put_refs(self.inner.as_ref(), &self.cipher, &self.uid, &self.pushed).await;
        }
        self.inner.put_cas(key, body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.inner.delete_cas(key, expected_etag).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn a_push_during_the_restore_is_not_overwritten() {
    let Purged {
        ctx, live, backup, uid, ..
    } = &purged_repo_with("hello\n").await;
    let pushed = refs(&[("refs/heads/main", "1111111111111111111111111111111111111111")]);
    let busy: Arc<dyn Backend> = Arc::new(PushedTo {
        inner: Arc::clone(live),
        cipher: Arc::clone(&ctx.cipher),
        uid: uid.clone(),
        pushed: pushed.clone(),
        armed: AtomicBool::new(true),
    });

    restore_repo(backup, &busy, &ctx.cipher, uid, None, Mode::Apply)
        .await
        .expect_err("the push must be reported, not undone");

    let (stored, _etag) = ctx.remote_for_uid(uid).get_manifest().await.unwrap();
    assert_eq!(stored, pushed);
    assert!(
        read(live, &format!("repos/{uid}/packs.json")).await.is_none(),
        "a catalog older than the refs"
    );
}

const NEWER: &str = "1111111111111111111111111111111111111111";

#[tokio::test]
async fn live_refs_that_differ_stop_the_restore_unless_told_to_go_over_them() {
    type Change = fn(&mut Manifest);
    let changes: [(Change, &[&str]); 4] = [
        (
            |live| {
                live.refs.insert("refs/heads/main".to_string(), NEWER.to_string());
                live.refs.insert("refs/heads/new".to_string(), NEWER.to_string());
            },
            &["refs/heads/main", "refs/heads/new"],
        ),
        // Deleted on purpose, maybe for what it held.
        (|live| live.refs.clear(), &["refs/heads/main"]),
        (|live| live.head = Some("refs/heads/other".to_string()), &["HEAD"]),
        (|_live| {}, &[]),
    ];
    for (change, differing) in changes {
        let Purged {
            ctx, live, backup, uid, ..
        } = &purged_repo_with("hello\n").await;
        let key = format!("repos/{uid}/refs.json");
        let (backed_up, _etag) = get_json::<Manifest>(backup.as_ref(), &key, &ctx.cipher).await.unwrap();
        let mut current = backed_up.clone();
        change(&mut current);
        put_refs(live.as_ref(), &ctx.cipher, uid, &current).await;
        let before = list_all_keys(live.as_ref(), "").await.unwrap();
        let restore = |mode| restore_repo(backup, live, &ctx.cipher, uid, None, mode);
        let stored = async || ctx.remote_for_uid(uid).get_manifest().await.unwrap().0;

        assert_eq!(restore(Mode::DryRun).await.unwrap().refs_changed, differing);
        let applied = restore(Mode::Apply).await;
        if differing.is_empty() {
            assert!(applied.unwrap().refs_restored);
            continue;
        }
        let refused = applied.unwrap_err();
        assert_eq!(refused.downcast_ref::<RefsDiffer>().unwrap().0, differing);
        assert_eq!(list_all_keys(live.as_ref(), "").await.unwrap(), before);
        assert_eq!(stored().await, current);

        assert_eq!(restore(Mode::ApplyOverRefs).await.unwrap().refs_changed, differing);
        assert_eq!(stored().await, backed_up);
    }
}

/// Damaged refs are a reason to restore, and can't be compared.
#[tokio::test]
async fn unreadable_live_refs_do_not_stop_the_restore() {
    let Purged {
        ctx, live, backup, uid, ..
    } = &purged_repo_with("hello\n").await;
    let key = format!("repos/{uid}/refs.json");
    let _ = live.put_cas(&key, b"damaged".to_vec(), None).await.unwrap();

    let report = restore_repo(backup, live, &ctx.cipher, uid, None, Mode::Apply)
        .await
        .unwrap();

    assert!(report.refs_restored, "{report:?}");
    assert_eq!(read(live, &key).await, read(backup, &key).await);
}

/// A repo that went by three names before `team/proj`, one of them taken by
/// another repo since the backup, and then purged.
async fn purged_after_moves() -> Purged {
    let dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let live = ctx.backend();
    let _ = live
        .put_cas(".conf/encryption.json", b"{\"salt\":\"test\"}".to_vec(), None)
        .await
        .unwrap();
    let owner = OwnerRef::User(account(&ctx, "team", None).await.uid);
    let create = async |name: &str| {
        repo::create(&ctx, name, None, Some(owner.clone()), None, Visibility::Public)
            .await
            .unwrap()
            .expect("the name is free")
    };
    let rename = async |from: &str, to: &str| {
        let repo = ctx.resolve_repo(from).await.unwrap().unwrap();
        repo::rename(&ctx, &repo, from, to, owner.clone(), None, Locale::En)
            .await
            .unwrap()
            .unwrap();
    };
    let resolved = create("team/first").await;
    for (from, to) in [
        ("team/first", "team/taken"),
        ("team/taken", "team/left"),
        ("team/left", "team/proj"),
    ] {
        rename(from, to).await;
    }
    create("team/other").await;
    rename("team/other", "team/elsewhere").await;
    let source = Source {
        bucket_name: &ctx.bucket,
        backend: &live,
        cipher: &ctx.cipher,
        config_path: &ctx.config_path,
    };
    let dest = format!("path:{}", backup_dir.path().display());
    let run = schedule::run_for(
        &source,
        Trigger::Cli,
        Overrides {
            dest: Some(&dest),
            ..Overrides::default()
        },
        no_kept_objects,
    )
    .await
    .unwrap();
    assert_eq!(run.outcome, Outcome::Ok, "backup failed: {:?}", run.error);

    repo::delete(&ctx, &resolved, "team/proj").await.unwrap();
    repo::purge(&ctx, &resolved, "team/proj").await.unwrap();
    create("team/taken").await;
    // Another repo left this name after the purge, so it is that one's now.
    create("team/left").await;
    rename("team/left", "team/newer").await;
    Purged {
        backup: backend(backup_dir.path()),
        _live_dir: dir,
        _backup_dir: backup_dir,
        ctx,
        live,
        uid: resolved.uid,
    }
}

impl Purged {
    async fn redirect(&self, former: &str) -> Option<Uid> {
        storage::settings::repo_redirect(self.live.as_ref(), &self.ctx.cipher, former)
            .await
            .unwrap()
    }

    async fn restore(&self, mode: Mode) -> RepoRestoreReport {
        restore_repo(&self.backup, &self.live, &self.ctx.cipher, &self.uid, None, mode)
            .await
            .unwrap()
    }

    /// Leaves the replica as the only source of the repo's entities.
    async fn drop_snapshots(&self) {
        let keys = list_all_keys(self.backup.as_ref(), ".conf/backups/").await.unwrap();
        let _ = self.backup.delete_many(&keys).await.unwrap();
    }
}

#[tokio::test]
async fn a_restored_repo_answers_under_its_former_names_that_are_still_free() {
    for snapshots in [true, false] {
        let purged = purged_after_moves().await;
        if !snapshots {
            purged.drop_snapshots().await;
        }
        let newer = purged.redirect("team/left").await.unwrap();
        assert_ne!(newer, purged.uid);

        let planned = purged.restore(Mode::DryRun).await;
        assert_eq!(planned.redirects, ["team/first"]);
        assert_eq!(purged.redirect("team/first").await, None, "a dry run must not write");

        let report = purged.restore(Mode::Apply).await;
        assert_eq!(report.entities_from == EntitySource::Replica, !snapshots);
        assert_eq!(report.redirects, ["team/first"]);
        assert!(report.redirect_failures.is_empty(), "{report:?}");
        assert_eq!(purged.redirect("team/first").await, Some(purged.uid.clone()));
        assert_eq!(purged.redirect("team/taken").await, None, "another repo's name");
        assert_eq!(purged.redirect("team/left").await, Some(newer));
        assert!(purged.redirect("team/other").await.is_some());

        let again = purged.restore(Mode::Apply).await;
        assert!(again.redirects.is_empty(), "{again:?}");
    }
}

async fn redirect_at(backend: &Arc<dyn Backend>, ctx: &AppContext, former: &str) -> Option<Uid> {
    storage::settings::repo_redirect(backend.as_ref(), &ctx.cipher, former)
        .await
        .unwrap()
}

async fn replicate(live: &Arc<dyn Backend>, ctx: &AppContext, backup: &Arc<dyn Backend>) -> BackupRun {
    let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);
    replica::sync(
        live,
        &ctx.cipher,
        backup,
        Selection::default(),
        2,
        ReplicaFloor::Keep,
        &mut run,
    )
    .await
    .unwrap();
    run
}

/// The replica keeps what the source deletes, so without a run that takes the
/// entry off it the redirect would come back once the name is free.
#[tokio::test]
async fn a_redirect_that_ended_before_a_backup_does_not_come_back_from_the_replica() {
    let dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let live = ctx.backend();
    let _ = live
        .put_cas(".conf/encryption.json", b"{\"salt\":\"test\"}".to_vec(), None)
        .await
        .unwrap();
    let owner = OwnerRef::User(account(&ctx, "team", None).await.uid);
    let create = async |name: &str| {
        repo::create(&ctx, name, None, Some(owner.clone()), None, Visibility::Public)
            .await
            .unwrap()
            .expect("the name is free")
    };
    let purge = async |repo: &ResolvedRepo, name: &str| {
        repo::delete(&ctx, repo, name).await.unwrap();
        repo::purge(&ctx, repo, name).await.unwrap();
    };
    let backup = backend(backup_dir.path());
    let back_up = async || {
        let run = replicate(&live, &ctx, &backup).await;
        assert!(run.failures.is_empty(), "{:?}", run.failures);
    };
    let moved = create("team/ended").await;
    for (from, to) in [("team/ended", "team/kept"), ("team/kept", "team/proj")] {
        repo::rename(&ctx, &moved, from, to, owner.clone(), None, Locale::En)
            .await
            .unwrap()
            .unwrap();
    }
    back_up().await;
    assert_eq!(redirect_at(&backup, &ctx, "team/ended").await, Some(moved.uid.clone()));

    let taker = create("team/ended").await;
    back_up().await;
    assert_eq!(redirect_at(&backup, &ctx, "team/ended").await, None);
    purge(&taker, "team/ended").await;
    purge(&moved, "team/proj").await;
    // The source has neither redirect now, but nothing took this name.
    back_up().await;
    assert_eq!(redirect_at(&backup, &ctx, "team/kept").await, Some(moved.uid.clone()));

    let report = restore_repo(&backup, &live, &ctx.cipher, &moved.uid, None, Mode::Apply)
        .await
        .unwrap();

    assert_eq!(report.entities_from, EntitySource::Replica);
    assert_eq!(report.redirects, ["team/kept"], "{report:?}");
    assert_eq!(redirect_at(&live, &ctx, "team/ended").await, None);
}

/// The server that backs up read who had the name while it was taken, and a
/// command has just freed it.
#[tokio::test]
async fn a_redirect_whose_name_another_process_has_just_freed_stays_at_the_replica() {
    let dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let live = ctx.backend();
    let _ = live
        .put_cas(".conf/encryption.json", b"{\"salt\":\"test\"}".to_vec(), None)
        .await
        .unwrap();
    let owner = OwnerRef::User(account(&ctx, "team", None).await.uid);
    let create = async |name: &str| {
        repo::create(&ctx, name, None, Some(owner.clone()), None, Visibility::Public)
            .await
            .unwrap()
            .expect("the name is free")
    };
    let backup = backend(backup_dir.path());
    let moved = create("team/former").await;
    repo::rename(
        &ctx,
        &moved,
        "team/former",
        "team/proj",
        owner.clone(),
        None,
        Locale::En,
    )
    .await
    .unwrap()
    .unwrap();
    replicate(&live, &ctx, &backup).await;
    let taker = create("team/former").await;
    let server: Arc<dyn Backend> = Arc::new(s3db::CachedBackend::new(
        Arc::clone(&live),
        s3db::CacheConfig::default(),
    ));
    let held = storage::settings::repo_name_claim(server.as_ref(), &ctx.cipher, "team/former").await;
    assert_eq!(held.unwrap(), Some(taker.uid.clone()));
    let config = storage::settings::get_repo_config(server.as_ref(), taker.uid.as_str(), &ctx.cipher).await;
    assert_eq!(config.unwrap().0.full_name, "team/former");
    repo::delete(&ctx, &taker, "team/former").await.unwrap();
    repo::purge(&ctx, &taker, "team/former").await.unwrap();

    let run = replicate(&server, &ctx, &backup).await;

    assert!(run.failures.is_empty(), "{:?}", run.failures);
    assert_eq!(redirect_at(&backup, &ctx, "team/former").await, Some(moved.uid));
}

#[tokio::test]
async fn a_replica_redirect_that_does_not_decrypt_fails_the_run_and_stays() {
    let purged = purged_after_moves().await;
    // Unpadded base64 of `team/taken`, which another repo has now.
    let key = ".conf/index/repo-redirect/dGVhbS90YWtlbg.json";
    let (_, etag) = purged.backup.get(key).await.unwrap();
    assert!(etag.is_some());
    let _ = purged
        .backup
        .put_cas(key, b"damaged".to_vec(), etag.as_deref())
        .await
        .unwrap();

    let run = replicate(&purged.live, &purged.ctx, &purged.backup).await;

    assert!(
        run.failures.iter().any(|line| line.starts_with(key)),
        "{:?}",
        run.failures
    );
    assert_eq!(purged.backup.get(key).await.unwrap().0, b"damaged");
}

#[tokio::test]
async fn a_redirect_that_does_not_decrypt_is_reported_and_never_written_over() {
    let purged = purged_after_moves().await;
    purged.drop_snapshots().await;
    // Unpadded base64 of `team/first` and `team/other`.
    let [first, other] = ["dGVhbS9maXJzdA", "dGVhbS9vdGhlcg"].map(|n| format!(".conf/index/repo-redirect/{n}.json"));
    for (bucket, key) in [(&purged.live, &first), (&purged.backup, &other)] {
        let (_, etag) = bucket.get(key).await.unwrap();
        let _ = bucket.put_cas(key, b"damaged".to_vec(), etag.as_deref()).await.unwrap();
    }

    let report = purged.restore(Mode::Apply).await;

    assert!(report.failures.is_empty(), "{report:?}");
    assert!(report.redirects.is_empty(), "{report:?}");
    assert_eq!(report.redirect_failures.len(), 2, "{report:?}");
    assert!(report.redirect_failures[0].starts_with(&other), "{report:?}");
    assert!(report.redirect_failures[1].starts_with("team/first: "), "{report:?}");
    assert_eq!(read(&purged.live, &first).await.unwrap(), b"damaged");
}
