//! What a restore, or a replica of an older source, never takes back: the
//! bucket's reader floor and the counters that number a repo's items.

use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_repo::{EntitySource, Mode, restore_repo};
use gitquarry_core::backup::snapshot;
use gitquarry_core::crypto::Cipher;
use gitquarry_core::migrations::{
    self, CURRENT_DATA_VERSION, PREVIOUS_RELEASE_REVISION, READER_FLOOR, STREAM_READER_FLOOR, Step,
};
use gitquarry_core::storage::entities::{RepoConfig, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, lfs_locks, merge_requests, settings};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{backend, cipher};
use gitquarry_tracker::storage::{issues, milestones};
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
            ReplicaFloor::Keep,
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

    /// The next issue, milestone, merge request and lock numbers.
    async fn mint(&self, uid: &Uid) -> [u64; 4] {
        let (live, cipher) = (self.live.as_ref(), &self.cipher);
        [
            issues::next_issue_number(live, cipher, uid).await.unwrap(),
            milestones::next_milestone_number(live, cipher, uid).await.unwrap(),
            merge_requests::next_mr_number(live, cipher, uid).await.unwrap(),
            lfs_locks::next_lock_id(live, cipher, uid).await.unwrap(),
        ]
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

/// What the live bucket holds and the snapshot doesn't was never migrated.
#[tokio::test]
async fn a_snapshot_of_a_migrated_bucket_leaves_what_the_live_one_has_pending() {
    let migrated = Buckets::new().await;
    // `stored-formats` refuses a bucket whose data key isn't wrapped.
    let (_, etag) = migrated.live.get(".conf/encryption.json").await.unwrap();
    let wrapped = b"{\"salt\":\"test\",\"wrapped_key\":\"test\"}".to_vec();
    let _ = migrated
        .live
        .put_cas(".conf/encryption.json", wrapped, etag.as_deref())
        .await
        .unwrap();
    migrations::run_pending(&migrated.live, &migrated.cipher, Step::Contract)
        .await
        .unwrap();
    let (at, _) = data_version(migrated.live.as_ref(), &migrated.cipher).await;
    assert_eq!(at, CURRENT_DATA_VERSION);
    migrated.snapshot().await;
    let live = Buckets::new().await;
    migrations::run_pending(&live.live, &live.cipher, Step::Rolling)
        .await
        .unwrap();
    let restored = Buckets {
        backup: Arc::clone(&migrated.backup),
        ..live
    };

    restored.restore_snapshot().await;

    let stored = migrations::stored_version(restored.live.as_ref(), &restored.cipher)
        .await
        .unwrap();
    assert_eq!(
        (stored.version, stored.min_reader),
        (PREVIOUS_RELEASE_REVISION, STREAM_READER_FLOOR)
    );
    let applied: Vec<_> = stored.applied.iter().map(|migration| migration.version).collect();
    assert_eq!(applied, [1, 2, 3]);
    let waiting = migrations::awaiting_contract(restored.live.as_ref(), &restored.cipher)
        .await
        .unwrap();
    assert_eq!(
        waiting.iter().map(|m| m.name).collect::<Vec<_>>(),
        ["stored-formats", "token-permissions"]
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

/// A push that lands while a replica of the previous release is written.
#[tokio::test]
async fn a_floor_raised_during_the_run_stays_out_of_a_replica_that_keeps_its_own() {
    let buckets = Buckets::new().await;
    buckets.raise_floor(READER_FLOOR).await;
    let (config, _) = buckets.live.get(".conf/encryption.json").await.unwrap();
    let _ = buckets
        .backup
        .put_cas(".conf/encryption.json", config, None)
        .await
        .unwrap();
    migrations::raise_reader_floor(buckets.backup.as_ref(), &buckets.cipher, READER_FLOOR)
        .await
        .unwrap();
    let (live, cipher) = (Arc::clone(&buckets.live), Arc::clone(&buckets.cipher));
    let push = async move {
        migrations::raise_reader_floor(live.as_ref(), &cipher, STREAM_READER_FLOOR)
            .await
            .unwrap();
    };
    let pushed_to = Arc::new(Interrupted::new(
        Arc::clone(&buckets.live),
        Before::Get,
        DATA_VERSION,
        push,
    ));
    let src: Arc<dyn Backend> = pushed_to.clone();

    let mut run = BackupRun::starting("test", Trigger::Cli);
    let (backup, cipher) = (&buckets.backup, &buckets.cipher);
    replica::sync(
        &src,
        cipher,
        backup,
        Selection::default(),
        2,
        ReplicaFloor::Keep,
        &mut run,
    )
    .await
    .unwrap();

    assert!(pushed_to.happened().await);
    assert_eq!(run.failures_total, 1, "{run:?}");
    assert!(run.failures[0].contains(DATA_VERSION), "{run:?}");
    let (_, floor) = data_version(backup.as_ref(), cipher).await;
    assert_eq!(floor, READER_FLOOR);
}

#[tokio::test]
async fn numbers_taken_since_the_snapshot_are_not_given_again() {
    let buckets = Buckets::new().await;
    let uid = buckets.repo().await;
    assert_eq!(buckets.mint(&uid).await, [1; 4]);
    buckets.snapshot().await;
    assert_eq!(buckets.mint(&uid).await, [2; 4]);
    assert_eq!(buckets.mint(&uid).await, [3; 4]);

    buckets.restore_snapshot().await;

    assert_eq!(buckets.mint(&uid).await, [4; 4]);
}

#[tokio::test]
async fn restoring_one_repo_does_not_rewind_its_numbers_either() {
    for from_snapshot in [true, false] {
        let buckets = Buckets::new().await;
        let uid = buckets.repo().await;
        assert_eq!(buckets.mint(&uid).await, [1; 4]);
        buckets.replicate().await;
        if from_snapshot {
            buckets.snapshot().await;
        }
        assert_eq!(buckets.mint(&uid).await, [2; 4]);

        let (backup, live) = (&buckets.backup, &buckets.live);
        let report = restore_repo(backup, live, &buckets.cipher, &uid, None, Mode::Apply)
            .await
            .unwrap();

        assert!(report.failures.is_empty(), "{report:?}");
        assert_eq!(report.entities_from != EntitySource::Replica, from_snapshot);
        assert_eq!(buckets.mint(&uid).await, [3; 4], "from a snapshot: {from_snapshot}");
    }
}

/// A purged repo has none of its own left.
#[tokio::test]
async fn a_repo_that_is_gone_gets_its_numbers_back() {
    let buckets = Buckets::new().await;
    let uid = buckets.repo().await;
    assert_eq!(buckets.mint(&uid).await, [1; 4]);
    buckets.snapshot().await;
    for (key, _) in buckets.live.list_prefix(&format!("repos/{uid}/")).await.unwrap() {
        let _ = buckets.live.delete(&key).await.unwrap();
    }

    buckets.restore_snapshot().await;

    assert_eq!(buckets.mint(&uid).await, [2; 4]);
}
