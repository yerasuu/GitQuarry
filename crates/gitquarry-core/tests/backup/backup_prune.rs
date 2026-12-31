use gitquarry_core::backup::inventory::Selection;
use gitquarry_core::backup::prune;
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_repo::Mode;
use gitquarry_core::backup::snapshot::{self, Blobs, DEFAULT_CLASSES};
use gitquarry_core::crypto::{Cipher, CompressionStrategy};
use gitquarry_core::storage::Backend;
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{backend, cipher, no_kept_objects};
use s3db::{CacheConfig, CachedBackend, InMemoryMetrics, MeteredBackend};
use std::sync::Arc;

const ENCRYPTION_KEY: &str = ".conf/encryption.json";
const DAY: u64 = 86400;

async fn put(b: &Arc<dyn Backend>, key: &str, body: &[u8]) {
    let (_, etag) = b.get(key).await.unwrap();
    let _ = b.put_cas(key, body.to_vec(), etag.as_deref()).await.unwrap();
}

async fn put_sealed(b: &Arc<dyn Backend>, c: &Cipher, key: &str, body: &[u8]) {
    let sealed = c.seal(key, body, CompressionStrategy::None).unwrap();
    let (_, etag) = b.get(key).await.unwrap();
    let _ = b.put_cas(key, sealed, etag.as_deref()).await.unwrap();
}

async fn exists(b: &Arc<dyn Backend>, key: &str) -> bool {
    b.get(key).await.unwrap().1.is_some()
}

async fn delete(b: &Arc<dyn Backend>, key: &str) {
    let _ = b.delete(key).await.unwrap();
}

/// A source and a destination already in sync, plus one key at the
/// destination the source has since lost.
async fn synced_pair(
    src_root: &std::path::Path,
    dest_root: &std::path::Path,
) -> (Arc<dyn Backend>, Arc<dyn Backend>, Arc<Cipher>) {
    let src = backend(src_root);
    let dest = backend(dest_root);
    let c = cipher();
    put(&src, ENCRYPTION_KEY, b"{\"salt\":\"abc\"}").await;
    put_sealed(&src, &c, "repos/r1/objects/pack/pack-keep.pack", b"kept").await;
    put_sealed(&src, &c, "repos/r1/objects/pack/pack-gone.pack", b"doomed").await;

    let mut run = BackupRun::starting("path:dest", Trigger::Cli);
    replica::sync(&src, &c, &dest, Selection::default(), 2, ReplicaFloor::Keep, &mut run)
        .await
        .unwrap();
    // Now it's only at the destination -- a repack replaced it, say.
    delete(&src, "repos/r1/objects/pack/pack-gone.pack").await;
    (src, dest, c)
}

#[tokio::test]
async fn the_first_pass_only_notes_an_orphan() {
    let src_dir = tempfile::tempdir().unwrap();
    let dest_dir = tempfile::tempdir().unwrap();
    let (src, dest, c) = synced_pair(src_dir.path(), dest_dir.path()).await;

    let outcome = prune::prune_replica(
        &src,
        &dest,
        &c,
        Selection::default(),
        7 * DAY,
        1_000_000,
        no_kept_objects,
    )
    .await
    .unwrap();
    assert_eq!(outcome.noted, 1);
    assert_eq!(outcome.deleted, 0);
    // Still there, which is the entire point of the grace period.
    assert!(exists(&dest, "repos/r1/objects/pack/pack-gone.pack").await);
    assert!(exists(&dest, "repos/r1/objects/pack/pack-keep.pack").await);
}

#[tokio::test]
async fn a_second_pass_inside_the_grace_period_still_deletes_nothing() {
    let src_dir = tempfile::tempdir().unwrap();
    let dest_dir = tempfile::tempdir().unwrap();
    let (src, dest, c) = synced_pair(src_dir.path(), dest_dir.path()).await;

    prune::prune_replica(
        &src,
        &dest,
        &c,
        Selection::default(),
        7 * DAY,
        1_000_000,
        no_kept_objects,
    )
    .await
    .unwrap();
    let outcome = prune::prune_replica(
        &src,
        &dest,
        &c,
        Selection::default(),
        7 * DAY,
        1_000_000 + DAY,
        no_kept_objects,
    )
    .await
    .unwrap();
    assert_eq!(outcome.deleted, 0);
    assert_eq!(outcome.noted, 0, "the note already exists, it shouldn't be re-made");
    assert!(exists(&dest, "repos/r1/objects/pack/pack-gone.pack").await);
}

#[tokio::test]
async fn a_pass_past_the_grace_period_deletes_the_orphan_only() {
    let src_dir = tempfile::tempdir().unwrap();
    let dest_dir = tempfile::tempdir().unwrap();
    let (src, dest, c) = synced_pair(src_dir.path(), dest_dir.path()).await;

    prune::prune_replica(
        &src,
        &dest,
        &c,
        Selection::default(),
        7 * DAY,
        1_000_000,
        no_kept_objects,
    )
    .await
    .unwrap();
    let outcome = prune::prune_replica(
        &src,
        &dest,
        &c,
        Selection::default(),
        7 * DAY,
        1_000_000 + 8 * DAY,
        no_kept_objects,
    )
    .await
    .unwrap();

    assert_eq!(outcome.deleted, 1);
    assert!(!exists(&dest, "repos/r1/objects/pack/pack-gone.pack").await);
    // Everything the source still has is untouched, encryption config included.
    assert!(exists(&dest, "repos/r1/objects/pack/pack-keep.pack").await);
    assert!(exists(&dest, ENCRYPTION_KEY).await);
}

#[tokio::test]
async fn an_orphan_that_comes_back_loses_its_note_and_survives() {
    let src_dir = tempfile::tempdir().unwrap();
    let dest_dir = tempfile::tempdir().unwrap();
    let (src, dest, c) = synced_pair(src_dir.path(), dest_dir.path()).await;

    prune::prune_replica(
        &src,
        &dest,
        &c,
        Selection::default(),
        7 * DAY,
        1_000_000,
        no_kept_objects,
    )
    .await
    .unwrap();
    // Restored at the source (the repo was un-purged, the pack re-pushed).
    put(&src, "repos/r1/objects/pack/pack-gone.pack", b"doomed").await;

    let outcome = prune::prune_replica(
        &src,
        &dest,
        &c,
        Selection::default(),
        7 * DAY,
        1_000_000 + DAY,
        no_kept_objects,
    )
    .await
    .unwrap();
    assert_eq!(outcome.cleared, 1);
    assert_eq!(outcome.deleted, 0);

    // And because the note is gone, a later pass has to start the clock over
    // rather than delete on the strength of the old note.
    delete(&src, "repos/r1/objects/pack/pack-gone.pack").await;
    let outcome = prune::prune_replica(
        &src,
        &dest,
        &c,
        Selection::default(),
        7 * DAY,
        1_000_000 + 20 * DAY,
        no_kept_objects,
    )
    .await
    .unwrap();
    assert_eq!(outcome.deleted, 0, "the grace period must measure continuous absence");
    assert_eq!(outcome.noted, 1);
    assert!(exists(&dest, "repos/r1/objects/pack/pack-gone.pack").await);
}

/// The object can be a pack of 1 GiB, and a `get` holds all of it in memory.
#[tokio::test]
async fn an_orphan_that_came_back_is_recognized_without_downloading_it() {
    let src_dir = tempfile::tempdir().unwrap();
    let dest_dir = tempfile::tempdir().unwrap();
    let (src, dest, c) = synced_pair(src_dir.path(), dest_dir.path()).await;
    let grace = 7 * DAY;
    prune::prune_replica(&src, &dest, &c, Selection::default(), grace, DAY, no_kept_objects)
        .await
        .unwrap();
    put(&src, "repos/r1/objects/pack/pack-gone.pack", b"doomed").await;
    let metrics = Arc::new(InMemoryMetrics::default());
    let src: Arc<dyn Backend> = Arc::new(MeteredBackend::new(src, metrics.clone()));

    let outcome = prune::prune_replica(&src, &dest, &c, Selection::default(), grace, 2 * DAY, no_kept_objects)
        .await
        .unwrap();

    assert_eq!(outcome.cleared, 1);
    assert_eq!(metrics.counter_value("s3db_backend_get_total"), None);
}

/// The server's cache still has the pack that a repack in another process deleted.
#[tokio::test]
async fn an_orphan_still_in_the_read_cache_keeps_its_note() {
    let src_dir = tempfile::tempdir().unwrap();
    let dest_dir = tempfile::tempdir().unwrap();
    let (src, dest, c) = synced_pair(src_dir.path(), dest_dir.path()).await;
    let gone = "repos/r1/objects/pack/pack-gone.pack";
    put(&src, gone, b"doomed").await;
    let server: Arc<dyn Backend> = Arc::new(CachedBackend::new(Arc::clone(&src), CacheConfig::default()));
    assert!(exists(&server, gone).await);
    delete(&src, gone).await;

    let outcome = prune::prune_replica(&server, &dest, &c, Selection::default(), 7 * DAY, DAY, no_kept_objects)
        .await
        .unwrap();

    assert_eq!((outcome.noted, outcome.cleared), (1, 0));
}

#[tokio::test]
async fn a_zero_grace_still_takes_two_passes() {
    let src_dir = tempfile::tempdir().unwrap();
    let dest_dir = tempfile::tempdir().unwrap();
    let (src, dest, c) = synced_pair(src_dir.path(), dest_dir.path()).await;

    let first = prune::prune_replica(&src, &dest, &c, Selection::default(), 0, 1_000_000, no_kept_objects)
        .await
        .unwrap();
    assert_eq!(first.deleted, 0, "nothing is deleted the first time it's seen");
    let second = prune::prune_replica(&src, &dest, &c, Selection::default(), 0, 1_000_000, no_kept_objects)
        .await
        .unwrap();
    assert_eq!(second.deleted, 1);
}

#[tokio::test]
async fn the_ledger_and_previous_snapshots_are_never_treated_as_orphans() {
    let src_dir = tempfile::tempdir().unwrap();
    let dest_dir = tempfile::tempdir().unwrap();
    let src = backend(src_dir.path());
    let dest = backend(dest_dir.path());
    let c = cipher();
    put(&src, ENCRYPTION_KEY, b"{\"salt\":\"abc\"}").await;
    put(&dest, ENCRYPTION_KEY, b"{\"salt\":\"abc\"}").await;
    // Destination-only by design: a snapshot and a run record.
    put_sealed(&dest, &c, ".conf/backups/snap1/.conf/users/alice.json", b"alice").await;
    put_sealed(&dest, &c, ".conf/backup-runs/00001-aaaa.json", b"report").await;

    let outcome = prune::prune_replica(&src, &dest, &c, Selection::default(), 0, 1_000_000, no_kept_objects)
        .await
        .unwrap();
    assert_eq!(outcome.noted, 0);
    let outcome = prune::prune_replica(&src, &dest, &c, Selection::default(), 0, 1_000_000, no_kept_objects)
        .await
        .unwrap();
    assert_eq!(outcome.deleted, 0);
    assert!(exists(&dest, ".conf/backups/snap1/.conf/users/alice.json").await);
    assert!(exists(&dest, ".conf/backup-runs/00001-aaaa.json").await);
}

#[tokio::test]
async fn snapshot_retention_keeps_the_newest_and_deletes_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let dest = backend(dir.path());
    let c = cipher();
    put_sealed(&dest, &c, ".conf/users/alice.json", b"alice").await;
    for id in ["snap1", "snap2", "snap3", "snap4"] {
        let mut run = BackupRun::starting("self", Trigger::Cli);
        snapshot::capture(&dest, &c, &dest, &c, id, &DEFAULT_CLASSES, 2, &mut run)
            .await
            .unwrap();
    }

    assert_eq!(
        prune::prune_snapshots(&dest, &c, &dest, &c, 2, no_kept_objects)
            .await
            .unwrap()
            .deleted,
        2
    );
    let left: Vec<String> = snapshot::list(&dest, &c)
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(left, vec!["snap4", "snap3"]);
    // And the deleted snapshots' objects went with them.
    assert!(!exists(&dest, ".conf/backups/snap1/.conf/users/alice.json").await);
}

#[tokio::test]
async fn snapshot_retention_never_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let dest = backend(dir.path());
    let c = cipher();
    put_sealed(&dest, &c, ".conf/users/alice.json", b"alice").await;
    for id in ["snap1", "snap2"] {
        let mut run = BackupRun::starting("self", Trigger::Cli);
        snapshot::capture(&dest, &c, &dest, &c, id, &DEFAULT_CLASSES, 2, &mut run)
            .await
            .unwrap();
    }

    // A configured `0` is treated as 1: a retention setting shouldn't be
    // able to wipe every snapshot in one pass.
    assert_eq!(
        prune::prune_snapshots(&dest, &c, &dest, &c, 0, no_kept_objects)
            .await
            .unwrap()
            .deleted,
        1
    );
    assert_eq!(snapshot::list(&dest, &c).await.unwrap().len(), 1);
}

#[tokio::test]
async fn snapshot_retention_does_nothing_when_under_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let dest = backend(dir.path());
    let c = cipher();
    put_sealed(&dest, &c, ".conf/users/alice.json", b"alice").await;
    let mut run = BackupRun::starting("self", Trigger::Cli);
    snapshot::capture(&dest, &c, &dest, &c, "snap1", &DEFAULT_CLASSES, 2, &mut run)
        .await
        .unwrap();

    assert_eq!(
        prune::prune_snapshots(&dest, &c, &dest, &c, 5, no_kept_objects)
            .await
            .unwrap()
            .deleted,
        0
    );
    assert_eq!(snapshot::list(&dest, &c).await.unwrap().len(), 1);
}

#[tokio::test]
async fn audit_retention_drops_whole_old_months() {
    let dir = tempfile::tempdir().unwrap();
    let dest = backend(dir.path());
    for month in ["2026-05", "2026-06", "2026-07", "2026-08"] {
        put(&dest, &format!(".conf/audit/{month}/00001-aaaa.json"), b"entry").await;
        put(&dest, &format!(".conf/audit/{month}/00002-bbbb.json"), b"entry").await;
    }

    assert_eq!(prune::prune_audit_months(&dest, 2).await.unwrap(), 2);
    for kept in ["2026-07", "2026-08"] {
        assert!(exists(&dest, &format!(".conf/audit/{kept}/00001-aaaa.json")).await);
    }
    for dropped in ["2026-05", "2026-06"] {
        assert!(!exists(&dest, &format!(".conf/audit/{dropped}/00001-aaaa.json")).await);
        assert!(!exists(&dest, &format!(".conf/audit/{dropped}/00002-bbbb.json")).await);
    }
}

#[tokio::test]
async fn audit_retention_does_nothing_when_under_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let dest = backend(dir.path());
    put(&dest, ".conf/audit/2026-08/00001-aaaa.json", b"entry").await;
    assert_eq!(prune::prune_audit_months(&dest, 12).await.unwrap(), 0);
    assert!(exists(&dest, ".conf/audit/2026-08/00001-aaaa.json").await);
}

#[tokio::test]
async fn audit_retention_leaves_pre_month_bucket_entries_alone() {
    let dir = tempfile::tempdir().unwrap();
    let dest = backend(dir.path());
    // Written before month bucketing existed: flat under the root, no month
    // segment to judge it by.
    put(&dest, ".conf/audit/00001-legacy.json", b"entry").await;
    for month in ["2026-07", "2026-08"] {
        put(&dest, &format!(".conf/audit/{month}/00001-aaaa.json"), b"entry").await;
    }

    assert_eq!(prune::prune_audit_months(&dest, 1).await.unwrap(), 1);
    assert!(exists(&dest, ".conf/audit/00001-legacy.json").await);
    assert!(exists(&dest, ".conf/audit/2026-08/00001-aaaa.json").await);
}

async fn put_stream_sealed(b: &Arc<dyn Backend>, c: &Cipher, key: &str, body: &[u8]) {
    let plain = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(plain.path(), body).unwrap();
    let sealed = tempfile::NamedTempFile::new().unwrap();
    c.seal_stream(key, plain.path(), sealed.path()).await.unwrap();
    b.put_stream(key, sealed.path()).await.unwrap();
}

async fn read_stream_sealed(b: &Arc<dyn Backend>, c: &Cipher, key: &str) -> Vec<u8> {
    let sealed = tempfile::NamedTempFile::new().unwrap();
    b.get_stream(key, sealed.path()).await.unwrap();
    let plain = tempfile::NamedTempFile::new().unwrap();
    c.open_stream(key, sealed.path(), plain.path()).await.unwrap();
    std::fs::read(plain.path()).unwrap()
}

/// A pack and an LFS object (one over the 1 MiB cut-off) every blob snapshot
/// below captures, plus one pack only the newer snapshot sees.
const BLOBS: [(&str, usize); 5] = [
    ("repos/r1/objects/pack/pack-aa.pack", 300),
    ("repos/r1/objects/pack/pack-aa.idx", 150),
    ("repos/r1/lfs/big", (1 << 20) + 7),
    ("repos/r1/objects/pack/pack-new.pack", 400),
    ("repos/r1/objects/pack/pack-new.idx", 150),
];

fn body(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[tokio::test]
async fn pruning_a_blob_snapshot_keeps_the_newer_snapshots_copies_and_the_live_blobs() {
    let dir = tempfile::tempdir().unwrap();
    let restored_dir = tempfile::tempdir().unwrap();
    let live = backend(dir.path());
    let c = cipher();
    let classes = snapshot::classes(&Selection::default(), Blobs::Capture);
    for (i, id) in ["snap1", "snap2"].into_iter().enumerate() {
        for &(key, len) in &BLOBS[..3 + 2 * i] {
            put_stream_sealed(&live, &c, key, &body(len)).await;
        }
        let mut run = BackupRun::starting("self", Trigger::Cli);
        let manifest = snapshot::capture(&live, &c, &live, &c, id, &classes, 2, &mut run)
            .await
            .unwrap();
        assert!(manifest.complete, "{:?}", run.failures);
    }

    assert_eq!(
        prune::prune_snapshots(&live, &c, &live, &c, 1, no_kept_objects)
            .await
            .unwrap()
            .deleted,
        1
    );
    for (key, len) in BLOBS {
        assert!(!exists(&live, &format!(".conf/backups/snap1/{key}")).await, "{key}");
        // Each snapshot holds its own copy, so snap1's deletion can't reach
        // snap2's, and nothing outside `.conf/backups/snap1/` is touched.
        assert!(exists(&live, &format!(".conf/backups/snap2/{key}")).await, "{key}");
        assert_eq!(read_stream_sealed(&live, &c, key).await, body(len), "{key}");
    }

    let restored = backend(restored_dir.path());
    let report = snapshot::restore(&live, &c, restored.as_ref(), &c, "snap2", Mode::Apply)
        .await
        .unwrap();
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let packs = crate::restored_pack_files(restored.as_ref(), &c).await;
    assert_eq!(packs.len(), 4);
    for (key, len) in BLOBS {
        if key.contains("/objects/pack/") {
            assert!(packs.contains(&body(len)), "{key}");
        } else {
            assert_eq!(read_stream_sealed(&restored, &c, key).await, body(len), "{key}");
        }
    }
}

#[tokio::test]
async fn replica_retention_never_takes_blob_snapshot_copies_for_orphans() {
    let src_dir = tempfile::tempdir().unwrap();
    let dest_dir = tempfile::tempdir().unwrap();
    let src = backend(src_dir.path());
    let dest = backend(dest_dir.path());
    let c = cipher();
    let (key, len) = BLOBS[0];
    put_stream_sealed(&src, &c, key, &body(len)).await;
    let classes = snapshot::classes(&Selection::default(), Blobs::Capture);
    let mut run = BackupRun::starting("path:dest", Trigger::Cli);
    snapshot::capture(&src, &c, &dest, &c, "snap1", &classes, 2, &mut run)
        .await
        .unwrap();

    // Grace 0 still needs two passes: the second is the one that would delete.
    for _ in 0..2 {
        let outcome = prune::prune_replica(&src, &dest, &c, Selection::default(), 0, 10 * DAY, no_kept_objects)
            .await
            .unwrap();
        assert_eq!(outcome.deleted, 0);
    }
    assert!(exists(&dest, &format!(".conf/backups/snap1/{key}")).await);
}

#[tokio::test]
async fn pruning_keeps_the_newest_complete_snapshot_behind_incomplete_ones() {
    let dir = tempfile::tempdir().unwrap();
    let live = backend(dir.path());
    let c = cipher();
    put_sealed(&live, &c, ".conf/users/alice.json", b"alice").await;
    for id in ["snap1", "snap2"] {
        let mut run = BackupRun::starting("self", Trigger::Cli);
        let manifest = snapshot::capture(&live, &c, &live, &c, id, &DEFAULT_CLASSES, 2, &mut run)
            .await
            .unwrap();
        assert!(manifest.complete, "{:?}", run.failures);
    }
    let _ = live
        .put_cas(".conf/users/bob.json", b"damaged".to_vec(), None)
        .await
        .unwrap();
    for id in ["snap3", "snap4"] {
        let mut run = BackupRun::starting("self", Trigger::Cli);
        let manifest = snapshot::capture(&live, &c, &live, &c, id, &DEFAULT_CLASSES, 2, &mut run)
            .await
            .unwrap();
        assert!(!manifest.complete);
    }

    assert_eq!(
        prune::prune_snapshots(&live, &c, &live, &c, 1, no_kept_objects)
            .await
            .unwrap()
            .deleted,
        2
    );

    let kept: Vec<_> = snapshot::list(&live, &c)
        .await
        .unwrap()
        .into_iter()
        .map(|manifest| manifest.id)
        .collect();
    assert_eq!(kept, ["snap4", "snap2"]);
}

#[tokio::test]
async fn a_snapshot_only_partly_deleted_is_listed_as_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let live = backend(dir.path());
    let c = cipher();
    put_sealed(&live, &c, ".conf/groups/team.json", b"team").await;
    put_sealed(&live, &c, ".conf/users/alice.json", b"alice").await;
    for id in ["snap1", "snap2"] {
        let mut run = BackupRun::starting("self", Trigger::Cli);
        snapshot::capture(&live, &c, &live, &c, id, &DEFAULT_CLASSES, 2, &mut run)
            .await
            .unwrap();
    }

    let refusing = Undeletable::over(Arc::clone(&live), ".conf/backups/snap1/.conf/users/");
    prune::prune_snapshots(&live, &c, &refusing, &c, 1, no_kept_objects)
        .await
        .expect_err("a delete the bucket refused is not a pruned snapshot");

    let half = snapshot::list(&live, &c).await.unwrap().pop().unwrap();
    assert_eq!(half.id, "snap1");
    assert!(!half.complete);

    assert_eq!(
        prune::prune_snapshots(&live, &c, &live, &c, 1, no_kept_objects)
            .await
            .unwrap()
            .deleted,
        1
    );
    assert_eq!(snapshot::list(&live, &c).await.unwrap().len(), 1);
}
