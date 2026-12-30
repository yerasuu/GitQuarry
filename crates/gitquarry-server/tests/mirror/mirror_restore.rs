//! The real binary against a repo one of whose tags an external mirror
//! deleted (#286): `gitquarry repack --apply` keeps the tag's objects while
//! the deletion record is within the mirror's retention and drops them
//! after it, and `gitquarry mirror` lists the record and restores the tag
//! from it. A queued release deletion beside the record is listed and
//! decided by `gitquarry mirror approve|cancel`, and never read by the
//! repack as a ref. `gitquarry backup` keeps the replica's packs the tag is
//! restored from when this server lost them.
//!
//! The tag's commit `c` is reachable from the tag alone, and the repo has
//! two packs, so a repack that keeps only what the manifest reaches leaves
//! `c` out.

use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::crypto::bootstrap;
use gitquarry_mirror_external::access::{self, ExternalMirror, RefDeletionMode};
use gitquarry_mirror_external::deletion::{
    DeletionClass, DeletionSide, PendingDeletion, PendingKind, PendingStatus, list_pending,
};
use gitquarry_mirror_external::domain;
use gitquarry_mirror_external::engine::{SyncTrigger, sync_mirror_once};
use gitquarry_test_support::{Work, ctx, git};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";
const REPO: &str = "alice/keep";
const MAIN: &str = "refs/heads/main";
const TAG: &str = "refs/tags/v1";

/// A bucket under `dir` the binary opens with [`PASSPHRASE`], holding
/// [`REPO`] after its tag [`TAG`] was deleted here by an `Auto` mirror
/// because the forge (a local bare repo) no longer had it.
struct Fixture {
    dir: tempfile::TempDir,
    config: PathBuf,
    /// Only reachable from the deleted tag.
    c: String,
    mirror_id: String,
    _work: Work,
    _target_dir: tempfile::TempDir,
}

/// An instance over the fixture's bucket. `mirrors` names a fresh cache
/// directory, so what it reads comes from the bucket, not from packs an
/// earlier instance left on disk.
async fn instance(dir: &Path, mirrors: &str) -> AppContext {
    let base = ctx(dir);
    let cipher = bootstrap::get_or_create_cipher(base.backend.as_ref(), PASSPHRASE)
        .await
        .unwrap();
    AppContext {
        cipher: Arc::new(cipher),
        mirrors_root: dir.join(mirrors),
        ..base
    }
}

async fn resolve(ctx: &AppContext) -> ResolvedRepo {
    ctx.resolve_repo(REPO).await.unwrap().unwrap()
}

impl Fixture {
    async fn new() -> Fixture {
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

        let work = Work::new().await;
        let a = work.commit(&[("f.txt", "a\n")], "a").await;
        git(work.path(), &["checkout", "-q", "--detach", &a]).await;
        let c = work.commit(&[("tagged.txt", "only the tag reaches this\n")], "c").await;
        git(work.path(), &["tag", "v1", &c]).await;
        git(work.path(), &["checkout", "-q", "main"]).await;

        let ctx = instance(dir.path(), "mirrors").await;
        let repo = gitquarry_test_support::repo(&ctx, REPO).await;
        work.push(&repo, MAIN).await;
        // A second push, so there are two packs to consolidate.
        let d = work.commit(&[("f.txt", "d\n")], "d").await;
        work.push(&repo, MAIN).await;

        let target_dir = tempfile::tempdir().unwrap();
        let target = target_dir.path().join("target.git");
        git(
            target_dir.path(),
            &["clone", "-q", "--bare", &work.path().to_string_lossy(), "target.git"],
        )
        .await;
        git(&target, &["tag", "-d", "v1"]).await;

        let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
            .await
            .unwrap();
        settings.mirror_extra_hosts.push("example.invalid".to_string());
        let _ = gitquarry_core::storage::settings::put_settings(
            ctx.backend().as_ref(),
            &settings,
            etag.as_deref(),
            &ctx.cipher,
        )
        .await
        .unwrap();
        let mirror = domain::create(
            &ctx,
            &repo.uid,
            ExternalMirror {
                remote_url: "https://example.invalid/acme/target.git".to_string(),
                token: gitquarry_mirror_external::publish::MirrorToken::new("test-token-286".to_string()),
                enabled: true,
                label: "target".to_string(),
                deletions: RefDeletionMode::Auto,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        for (name, sha) in [(MAIN, &d), (TAG, &c)] {
            access::update_last_synced(ctx.backend().as_ref(), &ctx.cipher, &repo.uid, &mirror.id, name, sha)
                .await
                .unwrap();
        }
        let (mut stored, _etag) = domain::get(&ctx, &repo.uid, &mirror.id).await.unwrap().unwrap();
        stored.remote_url = target.to_string_lossy().to_string();
        gitquarry_test_support::store_mirror(&ctx, &repo.uid, &stored.id, &stored).await;
        let report = sync_mirror_once(&ctx, &repo, &stored, SyncTrigger::Sweep)
            .await
            .unwrap();
        assert_eq!(report.deletions_applied, [TAG], "{report:?}");
        assert_eq!(repo.remote.list_pack_names().await.unwrap().len(), 2);

        Fixture {
            dir,
            config,
            c,
            mirror_id: mirror.id,
            _work: work,
            _target_dir: target_dir,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        let out = self.run_any(args);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        out
    }

    fn run_any(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_gitquarry"))
            .args(args)
            .env("GITQUARRY_CONFIG", &self.config)
            .output()
            .unwrap()
    }

    fn restore(&self, side: &str, apply: bool) -> Output {
        let mut args = vec![
            "mirror",
            "restore",
            "--repo",
            REPO,
            "--mirror",
            &self.mirror_id,
            "--ref",
            TAG,
            "--side",
            side,
        ];
        if apply {
            args.push("--apply");
        }
        self.run_any(&args)
    }

    async fn local_tag(&self) -> Option<String> {
        let ctx = instance(self.dir.path(), "mirrors-tag").await;
        let (manifest, _etag) = resolve(&ctx).await.remote.get_manifest().await.unwrap();
        manifest.refs.get(TAG).cloned()
    }

    /// Whether `sha` and its history can be read from the repo's packs as
    /// they are in the bucket now.
    async fn readable(&self, sha: &str, mirrors: &str) -> bool {
        let ctx = instance(self.dir.path(), mirrors).await;
        let repo = resolve(&ctx).await;
        let mirror = ctx.open_mirror(&repo).await.unwrap();
        gitquarry_core::git::objects_complete(&mirror.path, sha).await.unwrap()
    }

    async fn pack_count(&self) -> usize {
        let ctx = instance(self.dir.path(), "mirrors-count").await;
        resolve(&ctx).await.remote.list_pack_names().await.unwrap().len()
    }

    fn records(&self, repo: &ResolvedRepo) -> s3db::Collection {
        s3db::Collection::new_owned(format!(
            "{}/{}/mirrors/{}/pending-deletions",
            gitquarry_core::storage::REPOS_PREFIX,
            repo.uid,
            self.mirror_id
        ))
    }

    /// Adds a record of a deletion at `sha`, applied just now.
    async fn add_record(&self, sha: &str) {
        let mut record = self.applied().await.remove(0);
        let ctx = instance(self.dir.path(), "mirrors-add").await;
        let repo = resolve(&ctx).await;
        record.ref_name = "refs/tags/gone".to_string();
        record.expected_sha = sha.to_string();
        let _ = self
            .records(&repo)
            .put(ctx.backend().as_ref(), &ctx.cipher, "applied-by-hand", &record, None)
            .await
            .unwrap();
    }

    /// A second deletion record of [`TAG`], at `sha` and later than the
    /// fixture's one.
    async fn add_newer_record(&self, sha: &str) {
        self.age_record(1).await;
        let mut record = self.applied().await.remove(0);
        let ctx = instance(self.dir.path(), "mirrors-newer").await;
        let repo = resolve(&ctx).await;
        record.expected_sha = sha.to_string();
        record.created_at = gitquarry_core::storage::audit::format_unix_secs(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        );
        let _ = self
            .records(&repo)
            .put(ctx.backend().as_ref(), &ctx.cipher, "applied-newer", &record, None)
            .await
            .unwrap();
    }

    /// A release deletion of tag `v1` queued here the way the release pass
    /// queues one, under the name it gives it.
    async fn add_release_entry(&self) {
        let ctx = instance(self.dir.path(), "mirrors-release").await;
        let repo = resolve(&ctx).await;
        let entry = PendingDeletion {
            side: DeletionSide::Local,
            class: DeletionClass::Release,
            created_at: "2026-12-01T00:00:00Z".to_string(),
            kind: PendingKind::Release,
            tag: "v1".to_string(),
            precondition: "etag-of-v1".to_string(),
            ..Default::default()
        };
        let _ = self
            .records(&repo)
            .put(ctx.backend().as_ref(), &ctx.cipher, "release-local-7631", &entry, None)
            .await
            .unwrap();
    }

    async fn release_entry(&self) -> PendingDeletion {
        let ctx = instance(self.dir.path(), "mirrors-release-read").await;
        let repo = resolve(&ctx).await;
        list_pending(&ctx, &repo.uid, &self.mirror_id)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.kind == PendingKind::Release)
            .unwrap()
    }

    fn decide(&self, verb: &str, expect: &str) -> Output {
        self.run_any(&[
            "mirror",
            verb,
            "--repo",
            REPO,
            "--mirror",
            &self.mirror_id,
            "--side",
            "local",
            "--release",
            "v1",
            "--expect",
            expect,
        ])
    }

    /// Moves the one deletion record `days` into the past.
    async fn age_record(&self, days: u64) {
        let ctx = instance(self.dir.path(), "mirrors-age").await;
        let repo = resolve(&ctx).await;
        let collection = self.records(&repo);
        let names = collection.list_names(ctx.backend().as_ref()).await.unwrap();
        assert_eq!(names.len(), 1, "{names:?}");
        let (record, etag) = collection
            .get::<PendingDeletion>(ctx.backend().as_ref(), &ctx.cipher, &names[0])
            .await
            .unwrap();
        let mut record = record.unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        record.created_at = gitquarry_core::storage::audit::format_unix_secs(now - days * 24 * 60 * 60);
        let _ = collection
            .put(ctx.backend().as_ref(), &ctx.cipher, &names[0], &record, etag.as_deref())
            .await
            .unwrap();
    }

    async fn applied(&self) -> Vec<PendingDeletion> {
        let ctx = instance(self.dir.path(), "mirrors-records").await;
        let repo = resolve(&ctx).await;
        let mut records = list_pending(&ctx, &repo.uid, &self.mirror_id).await.unwrap();
        records.retain(|r| r.status == PendingStatus::Applied);
        records
    }
}

#[tokio::test]
async fn repack_keeps_the_objects_of_a_deleted_tag_that_can_be_restored() {
    let f = Fixture::new().await;
    assert_eq!(f.applied().await.len(), 1);

    let out = f.run(&["repack", REPO, "--apply"]);

    assert_eq!(f.pack_count().await, 1);
    assert!(f.readable(&f.c, "mirrors-after").await);
    assert!(String::from_utf8_lossy(&out.stderr).contains("keeping the objects of 1 deleted or overwritten ref(s)"));
}

#[tokio::test]
async fn repack_drops_the_objects_of_a_deleted_tag_once_its_record_expired() {
    let f = Fixture::new().await;
    f.age_record(31).await;
    assert!(f.readable(&f.c, "mirrors-before").await);

    f.run(&["repack", REPO, "--apply"]);

    assert_eq!(f.pack_count().await, 1);
    assert!(!f.readable(&f.c, "mirrors-after").await);
}

/// A record whose objects are already gone can't be restored either way; it
/// is reported, and the others are still kept.
#[tokio::test]
async fn repack_skips_a_record_whose_objects_are_already_gone() {
    let f = Fixture::new().await;
    f.add_record(&"1".repeat(40)).await;

    let out = f.run(&["repack", REPO, "--apply"]);

    assert_eq!(f.pack_count().await, 1);
    assert!(f.readable(&f.c, "mirrors-after").await);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("objects to keep are already missing"), "{stderr}");
    assert!(
        stderr.contains("keeping the objects of 1 deleted or overwritten ref(s)"),
        "{stderr}"
    );
}

#[tokio::test]
async fn mirror_deletions_lists_the_record_as_restorable() {
    let f = Fixture::new().await;

    let out = f.run(&["mirror", "deletions", "--repo", REPO]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&format!("mirror {} (target)", f.mirror_id)), "{stdout}");
    assert!(stdout.contains("records kept 30 days"), "{stdout}");
    assert!(stdout.contains(&format!("restorable local  {TAG} {}", f.c)), "{stdout}");
}

/// The whole story: the tag deleted here survives a repack and is restored
/// from its record, first as a dry run that writes nothing.
#[tokio::test]
async fn mirror_restore_brings_a_deleted_tag_back_after_a_repack() {
    let f = Fixture::new().await;
    f.run(&["repack", REPO, "--apply"]);

    let dry = f.restore("local", false);
    assert!(dry.status.success(), "{}", String::from_utf8_lossy(&dry.stderr));
    let stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(
        stdout.contains(&format!("would restore: local {TAG} at {}", f.c)),
        "{stdout}"
    );
    assert_eq!(f.local_tag().await, None);

    let applied = f.restore("local", true);
    assert!(applied.status.success(), "{}", String::from_utf8_lossy(&applied.stderr));
    assert!(String::from_utf8_lossy(&applied.stdout).contains("restored: local"));
    assert_eq!(f.local_tag().await, Some(f.c.clone()));
    assert!(f.readable(&f.c, "mirrors-restored").await);
    assert!(f.applied().await.is_empty(), "the record is marked restored");

    let listing = f.run(&["mirror", "deletions", "--repo", REPO, "--mirror", &f.mirror_id]);
    assert!(String::from_utf8_lossy(&listing.stdout).contains("restored   local"));
    let again = f.restore("local", true);
    assert!(!again.status.success());
}

/// The tag exists again here at another commit, which stays.
#[tokio::test]
async fn mirror_restore_takes_another_name_when_the_tag_exists_again() {
    let f = Fixture::new().await;
    let base = {
        let ctx = instance(f.dir.path(), "mirrors-again").await;
        let remote = resolve(&ctx).await.remote;
        let (mut manifest, etag) = remote.get_manifest().await.unwrap();
        let base = manifest.refs[MAIN].clone();
        manifest.refs.insert(TAG.to_string(), base.clone());
        let _ = remote.put_manifest(&manifest, etag.as_deref()).await.unwrap();
        base
    };
    let restore = |more: &[&str]| {
        let args = ["mirror", "restore", "--repo", REPO, "--mirror", &f.mirror_id];
        let out = f.run_any(&[&args[..], &["--ref", TAG, "--side", "local"], more].concat());
        let said = [out.stdout, out.stderr].concat();
        (out.status.success(), String::from_utf8(said).unwrap())
    };

    let (ok, said) = restore(&["--apply"]);
    assert!(!ok && said.contains("can use another name"), "{said}");
    let (ok, said) = restore(&["--apply", "--as", "rescued"]);
    assert!(!ok && said.contains("--as takes the full name"), "{said}");
    let (ok, said) = restore(&["--as", "refs/tags/rescued"]);
    assert!(ok, "{said}");
    let line = format!("would restore as refs/tags/rescued: local {TAG} at {}", f.c);
    assert!(said.contains(&line), "{said}");
    let (ok, said) = restore(&["--apply", "--as", "refs/tags/rescued"]);
    assert!(ok, "{said}");

    assert_eq!(f.local_tag().await, Some(base));
    let ctx = instance(f.dir.path(), "mirrors-rescued").await;
    let (manifest, _etag) = resolve(&ctx).await.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.refs.get("refs/tags/rescued"), Some(&f.c));
}

/// The tag was deleted twice, at two commits: `--expect` picks the record,
/// as the button next to each one in the settings tab does.
#[tokio::test]
async fn mirror_restore_takes_the_record_at_the_expected_sha() {
    let f = Fixture::new().await;
    let newer = {
        let ctx = instance(f.dir.path(), "mirrors-main").await;
        let (manifest, _etag) = resolve(&ctx).await.remote.get_manifest().await.unwrap();
        manifest.refs[MAIN].clone()
    };
    f.add_newer_record(&newer).await;
    let restore = |more: &[&str]| {
        let args = ["mirror", "restore", "--repo", REPO, "--mirror", &f.mirror_id];
        let out = f.run_any(&[&args[..], &["--ref", TAG, "--side", "local"], more].concat());
        let said = [out.stdout, out.stderr].concat();
        (out.status.success(), String::from_utf8(said).unwrap())
    };

    let (ok, said) = restore(&[]);
    assert!(
        ok && said.contains(&format!("would restore: local {TAG} at {newer}")),
        "{said}"
    );
    let (ok, said) = restore(&["--apply", "--expect", "not-a-sha"]);
    assert!(!ok && said.contains("--expect takes the sha"), "{said}");
    let (ok, said) = restore(&["--apply", "--expect", &"1".repeat(40)]);
    assert!(!ok && said.contains("can be restored"), "{said}");
    assert_eq!(f.local_tag().await, None);

    let (ok, said) = restore(&["--apply", "--expect", &f.c]);
    assert!(ok, "{said}");
    assert_eq!(f.local_tag().await, Some(f.c.clone()));
    let left: Vec<String> = f.applied().await.into_iter().map(|r| r.expected_sha).collect();
    assert_eq!(left, [newer]);
}

/// A record of the other side doesn't exist: nothing to restore.
#[tokio::test]
async fn mirror_restore_refuses_a_side_with_no_record() {
    let f = Fixture::new().await;

    let out = f.restore("remote", true);

    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("can be restored"));
    assert_eq!(f.local_tag().await, None);
}

#[tokio::test]
async fn a_queued_release_deletion_is_listed_decided_and_left_out_of_the_repack() {
    let f = Fixture::new().await;
    f.add_release_entry().await;

    let listing = f.run(&["mirror", "deletions", "--repo", REPO]);
    let stdout = String::from_utf8_lossy(&listing.stdout);
    assert!(stdout.contains("pending    local  release v1 etag-of-v1"), "{stdout}");

    let stale = f.decide("approve", "etag-before");
    assert!(!stale.status.success());
    assert!(
        String::from_utf8_lossy(&stale.stderr).contains("the release changed"),
        "{}",
        String::from_utf8_lossy(&stale.stderr)
    );
    assert_eq!(f.release_entry().await.status, PendingStatus::Pending);

    let archive = async |archived: bool| {
        let ctx = instance(f.dir.path(), "mirrors-archive").await;
        gitquarry_test_support::set_archived(&ctx, &resolve(&ctx).await, archived).await;
    };
    archive(true).await;
    let refused = f.decide("approve", "etag-of-v1");
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("unarchive it first"), "{stderr}");
    archive(false).await;

    let approved = f.decide("approve", "etag-of-v1");
    assert!(
        approved.status.success(),
        "{}",
        String::from_utf8_lossy(&approved.stderr)
    );
    assert!(String::from_utf8_lossy(&approved.stdout).contains("approved: local release v1 at etag-of-v1"));
    let entry = f.release_entry().await;
    assert_eq!(
        (entry.status, entry.decided_by.as_deref()),
        (PendingStatus::Approved, Some("operator"))
    );
    let cancelled = f.decide("cancel", "etag-of-v1");
    assert!(
        cancelled.status.success(),
        "{}",
        String::from_utf8_lossy(&cancelled.stderr)
    );
    assert_eq!(f.release_entry().await.status, PendingStatus::Cancelled);

    let out = f.run(&["repack", REPO, "--apply"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("keeping the objects of 1 deleted or overwritten ref(s)"));
    assert!(f.readable(&f.c, "mirrors-after").await);
}

#[tokio::test]
async fn mirror_approve_names_a_ref_or_a_release_and_the_value_it_saw() {
    let f = Fixture::new().await;
    for args in [
        vec!["--side", "local", "--expect", "etag"],
        vec!["--side", "local", "--ref", TAG, "--release", "v1", "--expect", "etag"],
        vec!["--side", "local", "--ref", TAG, "--expect", "not-a-sha"],
        vec!["--side", "local", "--release", "v1"],
        vec!["--side", "local", "--release", "../x", "--expect", "etag"],
        vec![
            "--side",
            "local",
            "--release",
            "v1",
            "--asset",
            "a/b",
            "--expect",
            "etag",
        ],
    ] {
        let mut full = vec!["mirror", "approve", "--repo", REPO, "--mirror", &f.mirror_id];
        full.extend(args.iter());
        let out = f.run_any(&full);
        assert!(!out.status.success(), "{args:?} was taken");
    }
    let missing = f.decide("approve", "etag-of-v1");
    assert!(String::from_utf8_lossy(&missing.stderr).contains("no such pending deletion"));
}

/// A repo whose bucket lost the packs holding the deleted tag's objects, all its
/// refs still being complete, after a backup that copied them. Returns the
/// replica's `--dest` directory and the keys lost.
async fn lost_after_a_backup(f: &Fixture) -> (PathBuf, Vec<String>) {
    let replica = f.dir.path().join("replica");
    std::fs::create_dir(&replica).unwrap();
    {
        let ctx = instance(f.dir.path(), "mirrors-settings").await;
        let (mut settings, etag) = gitquarry_core::storage::settings::get_settings(ctx.backend().as_ref(), &ctx.cipher)
            .await
            .unwrap();
        settings.backup_delete_grace_days = Some(0);
        settings.backup_snapshot = Some(false);
        let _ = gitquarry_core::storage::settings::put_settings(
            ctx.backend().as_ref(),
            &settings,
            etag.as_deref(),
            &ctx.cipher,
        )
        .await
        .unwrap();
    }
    back_up(f, &replica);
    let before = pack_keys(f, f.dir.path().join("bucket")).await;
    // A repack that sees the record as expired leaves just what losing those
    // packs would: the history of the refs, and none of the tag's.
    f.age_record(31).await;
    f.run(&["repack", REPO, "--apply"]);
    f.age_record(0).await;
    let after = pack_keys(f, f.dir.path().join("bucket")).await;
    let lost: Vec<_> = before.into_iter().filter(|key| !after.contains(key)).collect();
    assert_eq!(lost.len(), 4, "{lost:?}");
    assert!(!f.readable(&f.c, "mirrors-lost").await);
    (replica, lost)
}

fn back_up(f: &Fixture, replica: &Path) -> String {
    let out = f.run(&["backup", "--dest", &format!("path:{}", replica.display())]);
    String::from_utf8(out.stderr).unwrap()
}

async fn pack_keys(f: &Fixture, bucket: PathBuf) -> Vec<String> {
    let uid = resolve(&instance(f.dir.path(), "mirrors-uid").await).await.uid;
    let listed = gitquarry_test_support::backend(&bucket)
        .list_prefix(&format!("repos/{uid}/objects/pack/"))
        .await
        .unwrap();
    listed.into_iter().map(|(key, _size)| key).collect()
}

/// No ref reaches the tag's commit any more, only the record that can bring it
/// back, and the replica holds its last copy.
#[tokio::test]
async fn a_backup_keeps_the_lost_packs_a_deleted_tag_is_restored_from() {
    let f = Fixture::new().await;
    let (replica, lost) = lost_after_a_backup(&f).await;

    back_up(&f, &replica);
    let said = back_up(&f, &replica);

    let held = pack_keys(&f, replica.clone()).await;
    assert!(lost.iter().all(|key| held.contains(key)), "{said}");
    assert!(said.contains(&format!("local {TAG} deleted at")), "{said}");

    {
        let live = gitquarry_test_support::backend(&f.dir.path().join("bucket"));
        let replica = gitquarry_test_support::backend(&replica);
        for key in &lost {
            let (body, _etag) = replica.get(key).await.unwrap();
            let _ = live.put_cas(key, body, None).await.unwrap();
        }
    }
    let restored = f.restore("local", true);
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    assert_eq!(f.local_tag().await, Some(f.c.clone()));
}

#[tokio::test]
async fn a_backup_lets_the_packs_of_a_deleted_tag_go_once_its_record_expired() {
    let f = Fixture::new().await;
    let (replica, lost) = lost_after_a_backup(&f).await;
    f.age_record(31).await;

    back_up(&f, &replica);
    back_up(&f, &replica);

    let held = pack_keys(&f, replica).await;
    assert!(!lost.iter().any(|key| held.contains(key)), "{held:?}");
}

#[tokio::test]
async fn a_backup_keeps_the_lost_packs_while_a_deletion_record_is_not_readable() {
    let f = Fixture::new().await;
    let (replica, lost) = lost_after_a_backup(&f).await;
    f.age_record(31).await;
    {
        let ctx = instance(f.dir.path(), "mirrors-damage").await;
        let repo = resolve(&ctx).await;
        // It decrypts, so the copy has nothing against it.
        let _ = f
            .records(&repo)
            .put(ctx.backend().as_ref(), &ctx.cipher, "damaged", &"not a record", None)
            .await
            .unwrap();
    }

    back_up(&f, &replica);
    let said = back_up(&f, &replica);

    let held = pack_keys(&f, replica).await;
    assert!(lost.iter().all(|key| held.contains(key)), "{said}");
    assert!(said.contains("can't tell whether it is still needed"), "{said}");
}

#[tokio::test]
async fn mirror_restore_refuses_in_an_archived_repo() {
    let f = Fixture::new().await;
    {
        let ctx = instance(f.dir.path(), "mirrors-archive").await;
        gitquarry_test_support::set_archived(&ctx, &resolve(&ctx).await, true).await;
    }

    for apply in [false, true] {
        let out = f.restore("local", apply);

        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("unarchive it first"), "{stderr}");
    }
    assert_eq!(f.local_tag().await, None);
    assert_eq!(f.applied().await.len(), 1);
}
