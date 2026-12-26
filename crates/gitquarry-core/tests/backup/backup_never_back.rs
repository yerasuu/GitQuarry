//! What a restore, or a replica of an older source, never takes back.

use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_repo::{Mode, restore_repo};
use gitquarry_core::backup::snapshot;
use gitquarry_core::crypto::Cipher;
use gitquarry_core::migrations::{self, READER_FLOOR, STREAM_READER_FLOOR, Step};
use gitquarry_core::storage::entities::{RepoConfig, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, settings};
use gitquarry_test_support::{backend, cipher};
use std::sync::Arc;

const DATA_VERSION: &str = ".conf/data-version.json";

struct Buckets {
    live: Arc<dyn Backend>,
    backup: Arc<dyn Backend>,
    cipher: Arc<Cipher>,
    _dirs: [tempfile::TempDir; 2],
}

impl Buckets {
    async fn new() -> Self {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let live = backend(dirs[0].path());
        let _ = live
            .put_cas(".conf/encryption.json", b"{\"salt\":\"test\"}".to_vec(), None)
            .await
            .unwrap();
        Buckets {
            live,
            backup: backend(dirs[1].path()),
            cipher: cipher(),
            _dirs: dirs,
        }
    }

    async fn snapshot(&self) {
        let mut run = BackupRun::starting("test", Trigger::Cli);
        let (live, backup, cipher) = (&self.live, &self.backup, &self.cipher);
        snapshot::capture(live, cipher, backup, cipher, "s1", &[Class::Entities], 2, &mut run)
            .await
            .unwrap();
        assert_eq!(run.failures_total, 0, "{run:?}");
    }

    async fn replicate(&self) {
        let mut run = BackupRun::starting("test", Trigger::Cli);
        replica::sync(
            &self.live,
            &self.cipher,
            &self.backup,
            Selection::default(),
            2,
            &mut run,
        )
        .await
        .unwrap();
        assert_eq!(run.failures_total, 0, "{run:?}");
    }

    async fn restore_snapshot(&self) {
        let (live, backup, cipher) = (self.live.as_ref(), &self.backup, &self.cipher);
        let report = snapshot::restore(backup, cipher, live, cipher, "s1", Mode::Apply)
            .await
            .unwrap();
        assert!(report.failures.is_empty(), "{report:?}");
    }

    async fn raise_floor(&self, floor: u32) {
        migrations::raise_reader_floor(self.live.as_ref(), &self.cipher, floor)
            .await
            .unwrap();
    }

    async fn repo(&self) -> Uid {
        let uid = Uid::new();
        let config = RepoConfig {
            full_name: "team/proj".to_string(),
            visibility: Visibility::Private,
            ..RepoConfig::default()
        };
        let _ = settings::put_repo_config(self.live.as_ref(), uid.as_str(), &config, None, &self.cipher)
            .await
            .unwrap();
        uid
    }
}

/// The revision and the reader floor of a bucket.
async fn data_version(bucket: &dyn Backend, cipher: &Cipher) -> (u32, u32) {
    let stored = migrations::stored_version(bucket, cipher).await.unwrap();
    (stored.version, stored.min_reader)
}

#[tokio::test]
async fn a_snapshot_from_before_the_floor_was_raised_does_not_lower_it() {
    let buckets = Buckets::new().await;
    buckets.raise_floor(READER_FLOOR).await;
    buckets.snapshot().await;
    migrations::run_pending(&buckets.live, &buckets.cipher, Step::Contract)
        .await
        .unwrap();
    let (migrated, floor) = data_version(buckets.live.as_ref(), &buckets.cipher).await;
    assert_eq!(floor, STREAM_READER_FLOOR);
    assert!(migrated > 0);

    buckets.restore_snapshot().await;

    // The revision goes back, so the migrations run over what came back.
    assert_eq!(
        data_version(buckets.live.as_ref(), &buckets.cipher).await,
        (0, STREAM_READER_FLOOR)
    );
}

#[tokio::test]
async fn a_bucket_without_a_floor_takes_the_snapshots() {
    let buckets = Buckets::new().await;
    buckets.raise_floor(STREAM_READER_FLOOR).await;
    buckets.snapshot().await;
    let _ = buckets.live.delete(DATA_VERSION).await.unwrap();

    buckets.restore_snapshot().await;

    let (_, floor) = data_version(buckets.live.as_ref(), &buckets.cipher).await;
    assert_eq!(floor, STREAM_READER_FLOOR);
}

/// The packs of the replica go back as they are, to a live bucket that may be an
/// older copy which never held one in their format.
#[tokio::test]
async fn a_repo_restored_from_a_replica_brings_the_floor_its_objects_need() {
    let buckets = Buckets::new().await;
    let uid = buckets.repo().await;
    buckets.raise_floor(STREAM_READER_FLOOR).await;
    buckets.replicate().await;
    let _ = buckets.live.delete(DATA_VERSION).await.unwrap();

    let (backup, live) = (&buckets.backup, &buckets.live);
    restore_repo(backup, live, &buckets.cipher, &uid, None, Mode::DryRun)
        .await
        .unwrap();
    assert_eq!(data_version(live.as_ref(), &buckets.cipher).await, (0, 0));
    let report = restore_repo(backup, live, &buckets.cipher, &uid, None, Mode::Apply)
        .await
        .unwrap();

    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(
        data_version(live.as_ref(), &buckets.cipher).await,
        (0, STREAM_READER_FLOOR)
    );
}

/// Its packs stay there, since a replica loses nothing the source lacks.
#[tokio::test]
async fn a_replica_of_an_older_source_keeps_its_floor() {
    let buckets = Buckets::new().await;
    buckets.raise_floor(STREAM_READER_FLOOR).await;
    buckets.replicate().await;
    let _ = buckets.live.delete(DATA_VERSION).await.unwrap();
    buckets.raise_floor(READER_FLOOR).await;

    buckets.replicate().await;

    let (_, floor) = data_version(buckets.backup.as_ref(), &buckets.cipher).await;
    assert_eq!(floor, STREAM_READER_FLOOR);
}
