//! A backup never closes a replica to the release that made it: that replica is
//! the only way back once the live bucket's reader floor is above that release.

use gitquarry_core::app::AppContext;
use gitquarry_core::backup::report::{BackupRun, Outcome};
use gitquarry_core::backup::schedule;
use gitquarry_core::crypto::CompressionStrategy;
use gitquarry_core::migrations::{self, DataVersion, PREVIOUS_RELEASE_REVISION, STREAM_READER_FLOOR};
use gitquarry_core::storage::entities::ServerSettings;
use gitquarry_core::storage::settings::put_settings;
use gitquarry_core::storage::{Backend, list_all_keys};
use gitquarry_test_support::{backend, cipher, ctx, no_kept_objects};
use s3db::Singleton;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const ENCRYPTION: &str = ".conf/encryption.json";
const PACK: &str = "repos/r1/objects/pack/pack-aa.pack";

async fn put(bucket: &dyn Backend, key: &str, body: Vec<u8>) {
    let (_, etag) = bucket.get(key).await.unwrap();
    let _ = bucket.put_cas(key, body, etag.as_deref()).await.unwrap();
}

async fn install_key(bucket: &dyn Backend) {
    put(bucket, ENCRYPTION, b"{\"salt\":\"test\"}".to_vec()).await;
}

async fn contents(bucket: &dyn Backend) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for key in list_all_keys(bucket, "").await.unwrap() {
        let body = bucket.get(&key).await.unwrap().0;
        out.push((key, body));
    }
    out
}

async fn floor(bucket: &dyn Backend) -> u32 {
    migrations::stored_version(bucket, &cipher()).await.unwrap().min_reader
}

/// A server whose schedule replicates to `<root>/replica`, on a bucket at the
/// revision and floor of the release before.
async fn upgraded(root: &Path, settings: ServerSettings) -> (AppContext, PathBuf) {
    let replica = root.join("replica");
    std::fs::create_dir(&replica).unwrap();
    let ctx = ctx(root);
    let live = ctx.backend();
    install_key(live.as_ref()).await;
    record_previous_release(live.as_ref()).await;
    let settings = ServerSettings {
        backup_enabled: true,
        backup_dest: Some(format!("path:{}", replica.display())),
        ..settings
    };
    let _ = put_settings(live.as_ref(), &settings, None, &cipher()).await.unwrap();
    (ctx, replica)
}

async fn record_previous_release(bucket: &dyn Backend) {
    let state = DataVersion {
        version: PREVIOUS_RELEASE_REVISION,
        min_reader: PREVIOUS_RELEASE_REVISION,
        ..Default::default()
    };
    let _ = Singleton::new(".conf/data-version.json")
        .put(bucket, &cipher(), &state, None)
        .await
        .unwrap();
}

/// What the first push to this release stores.
async fn push(live: &Arc<dyn Backend>) {
    migrations::raise_reader_floor(live.as_ref(), &cipher(), STREAM_READER_FLOOR)
        .await
        .unwrap();
    let pack = cipher().seal(PACK, b"pack", CompressionStrategy::None).unwrap();
    put(live.as_ref(), PACK, pack).await;
}

async fn scheduled(ctx: &AppContext) -> BackupRun {
    schedule::run_if_due(ctx, no_kept_objects)
        .await
        .unwrap()
        .expect("a backup was due")
}

#[tokio::test]
async fn a_scheduled_backup_leaves_the_previous_release_its_replica() {
    let root = tempfile::tempdir().unwrap();
    let (ctx, replica) = upgraded(root.path(), ServerSettings::default()).await;
    let before = {
        let replica = backend(&replica);
        install_key(replica.as_ref()).await;
        record_previous_release(replica.as_ref()).await;
        contents(replica.as_ref()).await
    };
    push(&ctx.backend()).await;

    let run = scheduled(&ctx).await;

    assert_eq!(run.outcome, Outcome::Failed, "{run:?}");
    let error = run.error.unwrap();
    assert!(error.contains("gitquarry backup --raise-replica-floor"), "{error}");
    // Not "nothing": opening a `path:` replica changes the bytes of its file.
    assert!(error.contains("no object was written to this replica"), "{error}");
    assert_eq!(contents(backend(&replica).as_ref()).await, before);
}

#[tokio::test]
async fn a_replica_of_the_previous_release_takes_backups_until_the_floor_rises() {
    let root = tempfile::tempdir().unwrap();
    let (ctx, replica) = upgraded(root.path(), ServerSettings::default()).await;
    {
        let replica = backend(&replica);
        install_key(replica.as_ref()).await;
        record_previous_release(replica.as_ref()).await;
    }

    let run = scheduled(&ctx).await;
    assert_eq!(run.outcome, Outcome::Ok, "{run:?}");
    push(&ctx.backend()).await;
    let run = schedule::run_once(&ctx, run.trigger, no_kept_objects).await.unwrap();

    assert_eq!(run.outcome, Outcome::Failed, "{run:?}");
    assert_eq!(floor(backend(&replica).as_ref()).await, PREVIOUS_RELEASE_REVISION);
}

/// The replica this release starts right after the upgrade, before any push. A
/// first run cut short leaves the encryption config alone there, and credentials
/// that can't delete leave what `s3db` tried the endpoint out with.
#[tokio::test]
async fn a_replica_started_by_this_release_follows_the_floor_of_its_source() {
    for (cut_short, probes) in [(false, 0), (true, 0), (false, 3), (true, 3)] {
        let root = tempfile::tempdir().unwrap();
        let (ctx, replica) = upgraded(root.path(), ServerSettings::default()).await;
        if cut_short {
            install_key(backend(&replica).as_ref()).await;
        }
        for n in 0..probes {
            let probe = format!(".conf/s3-delete-probe/put-{n}");
            put(backend(&replica).as_ref(), &probe, b"probe".to_vec()).await;
        }

        let run = scheduled(&ctx).await;
        assert_eq!(run.outcome, Outcome::Ok, "{run:?}");
        push(&ctx.backend()).await;
        for _ in 0..2 {
            let run = schedule::run_once(&ctx, run.trigger, no_kept_objects).await.unwrap();
            assert_eq!(run.outcome, Outcome::Ok, "{run:?}");
        }

        let replica = backend(&replica);
        assert_eq!(floor(replica.as_ref()).await, STREAM_READER_FLOOR);
        assert!(replica.get(PACK).await.unwrap().1.is_some());
    }
}

#[tokio::test]
async fn a_replica_at_the_floor_of_its_source_takes_backups() {
    let root = tempfile::tempdir().unwrap();
    let (ctx, replica) = upgraded(root.path(), ServerSettings::default()).await;
    {
        let replica = backend(&replica);
        install_key(replica.as_ref()).await;
        record_previous_release(replica.as_ref()).await;
        migrations::raise_reader_floor(replica.as_ref(), &cipher(), STREAM_READER_FLOOR)
            .await
            .unwrap();
    }
    push(&ctx.backend()).await;

    let run = scheduled(&ctx).await;

    assert_eq!(run.outcome, Outcome::Ok, "{run:?}");
    assert!(backend(&replica).get(PACK).await.unwrap().1.is_some());
}

/// The data version goes with the entities, and the packs need its floor all the same.
#[tokio::test]
async fn a_replica_without_the_entities_records_its_floor() {
    let root = tempfile::tempdir().unwrap();
    let settings = ServerSettings {
        backup_include_entities: Some(false),
        ..Default::default()
    };
    let (ctx, replica) = upgraded(root.path(), settings).await;
    push(&ctx.backend()).await;

    let run = scheduled(&ctx).await;

    assert_eq!(run.outcome, Outcome::Ok, "{run:?}");
    assert_eq!(floor(backend(&replica).as_ref()).await, STREAM_READER_FLOOR);
}
