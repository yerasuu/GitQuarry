//! A snapshot holds package records but not, by default, their blobs:
//! `snapshot::restore` has to bring those back from the replica. The
//! packages here are published and downloaded with `gitquarry-artifacts`
//! itself, since core only shares key and record shapes with it.

use gitquarry_artifacts::config::Limits;
use gitquarry_artifacts::domain::package::{NewPackageFile, NewPackageVersion, publish_version};
use gitquarry_artifacts::storage::blob;
use gitquarry_artifacts::storage::reclaim::Removals;
use gitquarry_core::backup::dest::Source;
use gitquarry_core::backup::inventory::Selection;
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Outcome, Trigger};
use gitquarry_core::backup::restore_repo::Mode;
use gitquarry_core::backup::schedule::{self, Overrides};
use gitquarry_core::backup::snapshot::{self, DEFAULT_CLASSES, RestoreReport};
use gitquarry_core::migrations::{self, STREAM_READER_FLOOR};
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::entities::ServerSettings;
use gitquarry_core::storage::settings::put_settings;
use gitquarry_test_support::{backend, cipher, no_kept_objects};
use gitquarry_wire::Uid;
use gitquarry_wire::artifacts::NamespaceOwner;
use s3db::{Cas, Collection};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LIMITS: Limits = Limits {
    max_blob_bytes: 8 << 20,
    quota_bytes: 1 << 30,
    max_versions_per_package: 10,
    max_packument_bytes: 1 << 20,
    max_concurrent_downloads: 1,
    max_concurrent_publishes: 1,
    download_idle_timeout_secs: 60,
};
const NAME: &str = "@acme/tool";
const RECORD: &str = "artifacts/pkg/npm/@acme/tool/versions/1.0.0.json";

/// An instance with one two-file package, backed up as a scheduled run does
/// it: a replica and a default snapshot, `snap1`.
struct Instance {
    live: Arc<dyn Backend>,
    backup: Arc<dyn Backend>,
    /// Under and over the 1 MiB up to which a copy stays in memory.
    files: [(String, Vec<u8>); 2],
    dirs: [tempfile::TempDir; 3],
}

impl Instance {
    async fn backed_up() -> Self {
        let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
        let live = backend(dirs[0].path());
        let backup = backend(dirs[1].path());
        let _ = live
            .put_cas(".conf/encryption.json", b"{\"salt\":\"abc\"}".to_vec(), None)
            .await
            .unwrap();

        let bodies = [
            b"a small file".to_vec(),
            (0..(3 << 20)).map(|i| (i % 251) as u8).collect::<Vec<_>>(),
        ];
        let sources = bodies.each_ref().map(|body| {
            let source = tempfile::NamedTempFile::new_in(dirs[2].path()).unwrap();
            std::fs::write(source.path(), body).unwrap();
            source
        });
        let published = publish_version(
            live.as_ref(),
            &cipher(),
            &Removals::default(),
            &LIMITS,
            "npm",
            NAME,
            NewPackageVersion {
                owner: &NamespaceOwner::User(Uid::new()),
                version: "1.0.0",
                files: ["small.bin", "big.bin"]
                    .into_iter()
                    .zip(&sources)
                    .map(|(filename, source)| NewPackageFile {
                        filename,
                        source: source.path(),
                        sha256: None,
                    })
                    .collect(),
                format_metadata: serde_json::json!({ "name": NAME, "files": ["small.bin"] }),
                uploaded_by: "alice",
                guard: None,
            },
        )
        .await
        .unwrap();

        let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);
        replica::sync(
            &live,
            &cipher(),
            &backup,
            Selection::default(),
            2,
            ReplicaFloor::Keep,
            &mut run,
        )
        .await
        .unwrap();
        snapshot::capture(
            &live,
            &cipher(),
            &backup,
            &cipher(),
            "snap1",
            &DEFAULT_CLASSES,
            2,
            &mut run,
        )
        .await
        .unwrap();
        run.finish();
        assert_eq!(run.outcome, Outcome::Ok, "{:?}", run.failures);

        let [small, big] = bodies;
        let files = [
            (published.files[0].sha256.clone(), small),
            (published.files[1].sha256.clone(), big),
        ];
        Instance {
            live,
            backup,
            files,
            dirs,
        }
    }

    /// As [`Instance::backed_up`], with the package then lost from the live
    /// bucket, blobs included.
    async fn lost() -> Self {
        let instance = Self::backed_up().await;
        for (sha, _) in &instance.files {
            let _ = instance.live.delete(&key(sha)).await.unwrap();
        }
        let _ = instance.live.delete(RECORD).await.unwrap();
        instance
    }

    async fn restore(&self, dry_run: bool) -> RestoreReport {
        self.restore_to(self.live.as_ref(), dry_run).await
    }

    async fn restore_to(&self, live: &dyn Backend, dry_run: bool) -> RestoreReport {
        snapshot::restore(
            &self.backup,
            &cipher(),
            live,
            &cipher(),
            "snap1",
            if dry_run { Mode::DryRun } else { Mode::Apply },
        )
        .await
        .unwrap()
    }

    async fn download(&self, sha: &str) -> anyhow::Result<Vec<u8>> {
        let dest = self.dirs[2].path().join("downloaded");
        blob::download_blob(self.live.as_ref(), &cipher(), sha, &dest).await?;
        Ok(std::fs::read(&dest)?)
    }
}

/// `gitquarry_artifacts::storage::reclaim`'s mark on a blob.
#[derive(serde::Serialize)]
struct Mark {
    holder: u64,
    taken_at: u64,
}
const MARKS: Collection = Collection::new("artifacts/quota/reclaiming");

/// A live bucket whose registry is deleting another version of the same files:
/// it has read which versions exist just before [`RECORD`] is restored, and
/// removes the blobs a moment after.
#[derive(Debug)]
struct Deleting {
    inner: Arc<dyn Backend>,
    blobs: Vec<String>,
}

#[async_trait::async_trait]
impl Backend for Deleting {
    async fn put_cas(&self, at: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        if at == RECORD {
            let taken_at = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            for sha in &self.blobs {
                let mark = Mark { holder: 7, taken_at };
                let _ = MARKS.put(self.inner.as_ref(), &cipher(), sha, &mark, None).await?;
            }
            let (inner, blobs) = (Arc::clone(&self.inner), self.blobs.clone());
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                for sha in &blobs {
                    let _ = inner.delete(&key(sha)).await.unwrap();
                    let _ = inner.delete(&MARKS.key(sha).unwrap()).await.unwrap();
                }
            });
        }
        self.inner.put_cas(at, body, expected_etag).await
    }
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.inner.delete_cas(key, expected_etag).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }
    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> anyhow::Result<s3db::ListPage> {
        self.inner.list_page(prefix, after, limit).await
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

fn key(sha: &str) -> String {
    format!("artifacts/blobs/{sha}")
}

async fn raw(b: &Arc<dyn Backend>, key: &str) -> Option<Vec<u8>> {
    let (bytes, etag) = b.get(key).await.unwrap();
    etag.map(|_| bytes)
}

/// Seals `body` under `sealed_as` and stores it at `key`.
async fn plant(b: &Arc<dyn Backend>, key: &str, sealed_as: &str, body: &[u8]) {
    let plain = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(plain.path(), body).unwrap();
    let sealed = tempfile::NamedTempFile::new().unwrap();
    cipher()
        .seal_stream(sealed_as, plain.path(), sealed.path())
        .await
        .unwrap();
    b.put_stream(key, sealed.path()).await.unwrap();
}

#[tokio::test]
async fn a_restored_package_can_be_downloaded_again() {
    let instance = Instance::lost().await;

    let planned = instance.restore(true).await;
    assert!(planned.failures.is_empty(), "{:?}", planned.failures);
    assert!(raw(&instance.live, RECORD).await.is_none(), "a dry run must not write");
    for (sha, _) in &instance.files {
        assert!(
            raw(&instance.live, &key(sha)).await.is_none(),
            "a dry run must not write"
        );
    }

    let report = instance.restore(false).await;

    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!((report.blobs.copied, report.blobs.missing.len()), (2, 0));
    assert_eq!(
        (planned.blobs.copied, planned.blobs.bytes),
        (report.blobs.copied, report.blobs.bytes)
    );
    for (sha, body) in &instance.files {
        assert!(instance.download(sha).await.unwrap() == *body, "{sha}");
    }
}

#[tokio::test]
async fn a_blob_that_is_already_live_is_never_overwritten() {
    let instance = Instance::backed_up().await;
    let mut before = Vec::new();
    for (sha, body) in &instance.files {
        // The same content sealed again: other ciphertext than the replica's.
        plant(&instance.live, &key(sha), &key(sha), body).await;
        let live = raw(&instance.live, &key(sha)).await;
        assert!(live != raw(&instance.backup, &key(sha)).await);
        before.push(live);
    }

    let report = instance.restore(false).await;

    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(report.blobs.copied, 0);
    for ((sha, _), before) in instance.files.iter().zip(before) {
        assert!(raw(&instance.live, &key(sha)).await == before, "{sha}");
    }
}

#[tokio::test]
async fn a_restore_puts_back_what_a_delete_under_way_removes() {
    let instance = Instance::backed_up().await;
    let _ = instance.live.delete(RECORD).await.unwrap();
    let live = Deleting {
        inner: Arc::clone(&instance.live),
        blobs: instance.files.iter().map(|(sha, _)| sha.clone()).collect(),
    };

    let report = instance.restore_to(&live, false).await;

    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!((report.blobs.copied, report.blobs.missing.len()), (2, 0));
    for (sha, body) in &instance.files {
        assert!(instance.download(sha).await.unwrap() == *body, "{sha}");
    }
}

#[tokio::test]
async fn a_blob_nobody_holds_is_reported_and_the_rest_is_restored() {
    let instance = Instance::lost().await;
    let [(gone, _), (kept, body)] = &instance.files;
    let _ = instance.backup.delete(&key(gone)).await.unwrap();

    for dry_run in [true, false] {
        let report = instance.restore(dry_run).await;
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.blobs.copied, 1);
        assert_eq!(report.blobs.missing, [format!("{} (needed by {RECORD})", key(gone))]);
    }
    assert!(raw(&instance.live, RECORD).await.is_some());
    assert!(instance.download(kept).await.unwrap() == *body);
}

#[tokio::test]
async fn a_replica_blob_that_does_not_verify_is_a_failure_and_is_not_written() {
    let instance = Instance::lost().await;
    let [(moved, body), (forged, _)] = &instance.files;
    plant(&instance.backup, &key(moved), &key(forged), body).await;
    plant(&instance.backup, &key(forged), &key(forged), b"other content").await;

    for dry_run in [true, false] {
        let report = instance.restore(dry_run).await;
        assert_eq!(report.failures.len(), 2, "{:?}", report.failures);
        assert!(report.failures[0].starts_with(&key(moved)) && report.failures[0].contains("doesn't decrypt"));
        assert!(report.failures[1].starts_with(&key(forged)) && report.failures[1].contains("hashes to"));
        assert_eq!((report.blobs.copied, report.blobs.missing.len()), (0, 0));
    }
    for sha in [moved, forged] {
        assert!(raw(&instance.live, &key(sha)).await.is_none(), "{sha}");
    }
}

async fn replicate(live: &Arc<dyn Backend>, replica: &Arc<dyn Backend>) -> BackupRun {
    let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);
    replica::sync(
        live,
        &cipher(),
        replica,
        Selection::default(),
        2,
        ReplicaFloor::Keep,
        &mut run,
    )
    .await
    .unwrap();
    run.finish();
    run
}

/// Nothing is ever deleted at the replica, so a record stored there without its
/// blob would stay for good once the version is deleted at the source.
#[tokio::test]
async fn a_version_whose_blob_could_not_be_replicated_is_withheld() {
    for deleted_next in [true, false] {
        let Instance { live, files, dirs, .. } = &Instance::backed_up().await;
        let replica = backend(&dirs[2].path().join("replica"));
        let damaged = key(&files[0].0);
        let good = raw(live, &damaged).await.unwrap();
        plant(live, &damaged, "sealed for another key", b"a small file").await;

        let run = replicate(live, &replica).await;

        assert_eq!(run.outcome, Outcome::Partial);
        assert!(raw(&replica, RECORD).await.is_none(), "{:?}", run.failures);
        let withheld = format!("{RECORD}: withheld, {damaged}");
        assert!(
            run.failures.iter().any(|line| line.starts_with(&withheld)),
            "{:?}",
            run.failures
        );

        if deleted_next {
            for key in [RECORD, &damaged, &key(&files[1].0)] {
                let _ = live.delete(key).await.unwrap();
            }
        } else {
            let (_, etag) = live.get(&damaged).await.unwrap();
            let _ = live.put_cas(&damaged, good, etag.as_deref()).await.unwrap();
        }
        let run = replicate(live, &replica).await;

        assert_eq!(run.outcome, Outcome::Ok, "{:?}", run.failures);
        assert_eq!(raw(&replica, RECORD).await, raw(live, RECORD).await);
        assert_eq!(raw(&replica, RECORD).await.is_none(), deleted_next);
        assert_eq!(raw(&replica, &damaged).await.is_none(), deleted_next);
    }
}

/// A replica written before versions were withheld may hold one without its
/// file, and once the version is deleted at the source no run copies the file.
#[tokio::test]
async fn a_version_only_the_replica_holds_without_its_file_is_reported() {
    let Instance {
        live, backup, files, ..
    } = &Instance::lost().await;
    let run = replicate(live, backup).await;
    assert!(run.incomplete_versions.is_empty(), "{:?}", run.incomplete_versions);
    let lacking = key(&files[0].0);
    let _ = backup.delete(&lacking).await.unwrap();
    let record = raw(backup, RECORD).await;

    for _ in 0..2 {
        let run = replicate(live, backup).await;

        assert_eq!(
            run.incomplete_versions,
            [format!("{RECORD}: lacks 1 file(s), the first {lacking}")]
        );
        assert_eq!(run.incomplete_versions_total, 1);
        assert_eq!(
            run.outcome,
            Outcome::Ok,
            "a partial run would keep retention from removing it"
        );
        assert_eq!(raw(backup, RECORD).await, record);
        assert!(raw(backup, &key(&files[1].0)).await.is_some());
    }

    let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);
    let without_files = Selection {
        lfs: false,
        ..Selection::default()
    };
    replica::sync(live, &cipher(), backup, without_files, 2, ReplicaFloor::Keep, &mut run)
        .await
        .unwrap();
    assert!(run.incomplete_versions.is_empty(), "{:?}", run.incomplete_versions);
}

#[tokio::test]
async fn a_version_only_the_replica_holds_that_does_not_decrypt_is_a_failure_and_stays() {
    let Instance { live, backup, .. } = &Instance::lost().await;
    let (_, etag) = backup.get(RECORD).await.unwrap();
    let _ = backup
        .put_cas(RECORD, b"damaged".to_vec(), etag.as_deref())
        .await
        .unwrap();

    let run = replicate(live, backup).await;

    assert_eq!(run.outcome, Outcome::Partial);
    assert!(run.failures[0].starts_with(RECORD), "{:?}", run.failures);
    assert_eq!(raw(backup, RECORD).await.as_deref(), Some(&b"damaged"[..]));
}

/// A whole run, as the schedule and `gitquarry backup` do it.
async fn back_up(live: &Arc<dyn Backend>, dest: &str) -> BackupRun {
    let source = Source {
        bucket_name: "live",
        backend: live,
        cipher: &cipher(),
        config_path: Path::new("/nonexistent/gitquarry.toml"),
    };
    schedule::run_for(
        &source,
        Trigger::Cli,
        Overrides {
            dest: Some(dest),
            ..Overrides::default()
        },
        no_kept_objects,
    )
    .await
    .unwrap()
}

/// No listing shows a blob that isn't there, and the version is still published,
/// so the copy has nothing to fail on.
#[tokio::test]
async fn a_published_version_whose_file_the_source_lost_is_reported_by_every_run() {
    let Instance { live, files, dirs, .. } = &Instance::backed_up().await;
    let [first, second] = ["first", "second"].map(|name| {
        let dest = dirs[2].path().join(name);
        std::fs::create_dir(&dest).unwrap();
        format!("path:{}", dest.display())
    });
    let lacking = key(&files[0].0);
    for dest in [&first, "self"] {
        let run = back_up(live, dest).await;
        assert_eq!(run.outcome, Outcome::Ok, "{:?} {:?}", run.error, run.failures);
        assert!(run.broken_versions.is_empty(), "{:?}", run.broken_versions);
    }
    let _ = live.delete(&lacking).await.unwrap();
    let record = raw(live, RECORD).await;

    let line = format!("{RECORD}: lacks 1 file(s), the first {lacking}");
    for (dest, expected) in [
        (&first[..], format!("{line}; the replica holds 1 of them")),
        (&second, format!("{line}; the replica holds 0 of them")),
        (&second, format!("{line}; the replica holds 0 of them")),
        ("self", line.clone()),
    ] {
        let run = back_up(live, dest).await;

        assert_eq!(run.broken_versions, [expected], "{dest}");
        assert_eq!(run.broken_versions_total, 1);
        assert_eq!(run.outcome, Outcome::Ok, "{:?} {:?}", run.error, run.failures);
        assert!(run.incomplete_versions.is_empty(), "{:?}", run.incomplete_versions);
        assert_eq!(raw(live, RECORD).await, record);
        assert!(raw(live, &key(&files[1].0)).await.is_some());
    }
}

#[tokio::test]
async fn retention_keeps_the_replicas_copy_of_a_published_file_the_source_lost_and_says_so() {
    let Instance { live, files, dirs, .. } = &Instance::backed_up().await;
    let settings = ServerSettings {
        backup_snapshot: Some(false),
        backup_delete_grace_days: Some(0),
        ..Default::default()
    };
    let _ = put_settings(live.as_ref(), &settings, None, &cipher()).await.unwrap();
    let replica = dirs[2].path().join("replica");
    std::fs::create_dir(&replica).unwrap();
    let dest = format!("path:{}", replica.display());
    back_up(live, &dest).await;
    let lost = key(&files[0].0);
    let _ = live.delete(&lost).await.unwrap();

    for _ in 0..3 {
        let run = back_up(live, &dest).await;
        assert_eq!(run.outcome, Outcome::Ok, "{:?} {:?}", run.error, run.failures);
        assert_eq!(run.kept, [format!("{lost}: {RECORD} still names it")]);
        assert_eq!(run.kept_total, 1);
    }
    assert!(raw(&backend(&replica), &lost).await.is_some());
}

#[tokio::test]
async fn a_published_version_that_does_not_decrypt_is_listed_fails_the_copy_and_stays() {
    let Instance { live, .. } = &Instance::backed_up().await;
    let (_, etag) = live.get(RECORD).await.unwrap();
    let _ = live
        .put_cas(RECORD, b"damaged".to_vec(), etag.as_deref())
        .await
        .unwrap();

    let run = back_up(live, "self").await;

    assert_eq!(run.outcome, Outcome::Partial);
    assert!(
        run.failures.iter().all(|line| line.starts_with(RECORD)),
        "{:?}",
        run.failures
    );
    let unread = format!("{RECORD}: can't be read: ");
    assert_eq!(run.broken_versions_total, 1);
    assert!(run.broken_versions[0].starts_with(&unread), "{:?}", run.broken_versions);
    assert_eq!(raw(live, RECORD).await.as_deref(), Some(&b"damaged"[..]));
}

/// The blobs come from the replica as they are, which may be newer than the
/// snapshot, whose records and floor they come with.
#[tokio::test]
async fn blobs_bring_the_reader_floor_of_the_replica_they_come_from() {
    let instance = Instance::lost().await;
    migrations::raise_reader_floor(instance.backup.as_ref(), &cipher(), STREAM_READER_FLOOR)
        .await
        .unwrap();

    instance.restore(false).await;

    let stored = migrations::stored_version(instance.live.as_ref(), &cipher())
        .await
        .unwrap();
    assert_eq!(stored.min_reader, STREAM_READER_FLOOR);
}
