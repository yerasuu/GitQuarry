//! A snapshot holds package records but not, by default, their blobs:
//! `snapshot::restore` has to bring those back from the replica. The
//! packages here are published and downloaded with `gitquarry-artifacts`
//! itself, since core only shares key and record shapes with it.

use gitquarry_artifacts::config::Limits;
use gitquarry_artifacts::domain::package::{NewPackageFile, NewPackageVersion, publish_version};
use gitquarry_artifacts::storage::blob;
use gitquarry_artifacts::storage::reclaim::Removals;
use gitquarry_core::backup::inventory::Selection;
use gitquarry_core::backup::replica;
use gitquarry_core::backup::report::{BackupRun, Outcome, Trigger};
use gitquarry_core::backup::snapshot::{self, DEFAULT_CLASSES, RestoreReport};
use gitquarry_core::storage::Backend;
use gitquarry_test_support::{backend, cipher};
use gitquarry_wire::Uid;
use gitquarry_wire::artifacts::NamespaceOwner;
use std::sync::Arc;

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
        live.put_cas(".conf/encryption.json", b"{\"salt\":\"abc\"}".to_vec(), None)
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
            },
        )
        .await
        .unwrap();

        let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);
        replica::sync(&live, &cipher(), &backup, Selection::default(), 2, &mut run)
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
            instance.live.delete(&key(sha)).await.unwrap();
        }
        instance.live.delete(RECORD).await.unwrap();
        instance
    }

    async fn restore(&self, dry_run: bool) -> RestoreReport {
        snapshot::restore(&self.backup, &cipher(), self.live.as_ref(), &cipher(), "snap1", dry_run)
            .await
            .unwrap()
    }

    async fn download(&self, sha: &str) -> anyhow::Result<Vec<u8>> {
        let dest = self.dirs[2].path().join("downloaded");
        blob::download_blob(self.live.as_ref(), &cipher(), sha, &dest).await?;
        Ok(std::fs::read(&dest)?)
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
async fn a_blob_nobody_holds_is_reported_and_the_rest_is_restored() {
    let instance = Instance::lost().await;
    let [(gone, _), (kept, body)] = &instance.files;
    instance.backup.delete(&key(gone)).await.unwrap();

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
