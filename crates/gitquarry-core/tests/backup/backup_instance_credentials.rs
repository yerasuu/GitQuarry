//! `gitquarry-federation` files a sister's secret under the instance's own,
//! empty uid: `.conf/peer-tokens//<peer>.json`, sealed for that key. The
//! `files` engine lists it with a single slash, and a backup has to carry it
//! all the same.

use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::prune::prune_replica;
use gitquarry_core::backup::replica;
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Trigger};
use gitquarry_core::backup::restore_repo::Mode;
use gitquarry_core::backup::snapshot;
use gitquarry_core::crypto::CompressionStrategy;
use gitquarry_core::storage::Backend;
use gitquarry_test_support::{backend, cipher, files_backend, no_kept_objects};
use std::path::Path;
use std::sync::Arc;

const SECRET: &str = ".conf/peer-tokens//zeta.json";
const ARCHIVED: &str = ".conf/peer-tokens//.history/old/1.json";
/// They sort on both sides of `zeta` as the `files` engine lists it.
const OF_USERS: [&str; 2] = [".conf/peer-tokens/0a/acme.json", ".conf/peer-tokens/zz/acme.json"];

async fn put(b: &Arc<dyn Backend>, key: &str, body: &[u8]) {
    let sealed = cipher().seal(key, body, CompressionStrategy::None).unwrap();
    let (_, etag) = b.get(key).await.unwrap();
    let _ = b.put_cas(key, sealed, etag.as_deref()).await.unwrap();
}

/// What `key` holds, opened as whoever reads it does.
async fn open(b: &Arc<dyn Backend>, key: &str) -> Option<Vec<u8>> {
    let (sealed, etag) = b.get(key).await.unwrap();
    etag.map(|_| cipher().open(key, &sealed).unwrap())
}

async fn seed(b: &Arc<dyn Backend>) {
    let _ = b
        .put_cas(".conf/encryption.json", b"{\"salt\":\"abc\"}".to_vec(), None)
        .await
        .unwrap();
    for key in [SECRET, ARCHIVED].iter().chain(&OF_USERS) {
        put(b, key, key.as_bytes()).await;
    }
}

fn on(engine: &str, root: &Path) -> Arc<dyn Backend> {
    if engine == "files" {
        files_backend(root)
    } else {
        backend(root)
    }
}

async fn replicate(src: &Arc<dyn Backend>, dest: &Arc<dyn Backend>) -> BackupRun {
    let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);
    replica::sync(
        src,
        &cipher(),
        dest,
        Selection::default(),
        2,
        ReplicaFloor::Keep,
        &mut run,
    )
    .await
    .unwrap();
    assert_eq!(run.failures_total, 0, "{:?}", run.failures);
    run
}

#[tokio::test]
async fn a_replica_carries_a_sisters_secret_between_any_two_engines() {
    for (from, to) in [
        ("files", "redb"),
        ("files", "files"),
        ("redb", "files"),
        ("redb", "redb"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = (on(from, &dir.path().join("a")), on(to, &dir.path().join("b")));
        seed(&src).await;

        replicate(&src, &dest).await;
        for key in [SECRET, ARCHIVED].iter().chain(&OF_USERS) {
            assert_eq!(
                open(&dest, key).await.as_deref(),
                Some(key.as_bytes()),
                "{from} to {to}: {key}"
            );
        }

        // A new handshake replaces it, and the next run must not take the old one for the same.
        put(&src, SECRET, b"replaced").await;
        replicate(&src, &dest).await;
        assert_eq!(
            open(&dest, SECRET).await.as_deref(),
            Some(&b"replaced"[..]),
            "{from} to {to}"
        );

        for _ in 0..2 {
            let pruned = prune_replica(&src, &dest, &cipher(), Selection::default(), 0, 1, no_kept_objects)
                .await
                .unwrap();
            assert_eq!((pruned.noted, pruned.deleted), (0, 0), "{from} to {to}");
        }
    }
}

#[tokio::test]
async fn a_snapshot_of_the_files_engine_is_complete_and_leaves_a_sisters_secret_as_it_is() {
    for (from, to) in [("files", "redb"), ("files", "files"), ("redb", "files")] {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = (on(from, &dir.path().join("a")), on(to, &dir.path().join("b")));
        seed(&src).await;
        let mut run = BackupRun::starting("path:/tmp/snapshots", Trigger::Cli);

        let manifest = snapshot::capture(&src, &cipher(), &dest, &cipher(), "s1", &[Class::Entities], 2, &mut run)
            .await
            .unwrap();
        assert!(manifest.complete, "{from} to {to}: {:?}", run.failures);

        put(&src, SECRET, b"changed since").await;
        let report = snapshot::restore(&dest, &cipher(), src.as_ref(), &cipher(), "s1", Mode::Apply)
            .await
            .unwrap();
        assert!(report.failures.is_empty(), "{from} to {to}: {:?}", report.failures);
        assert!(report.revoked.is_empty(), "{from} to {to}: {:?}", report.revoked);
        assert_eq!(open(&src, SECRET).await.as_deref(), Some(&b"changed since"[..]));
        // The manifest is one more.
        let deleted = snapshot::delete(&dest, &cipher(), "s1").await.unwrap() as u64;
        assert_eq!(deleted, manifest.objects + 1, "{from} to {to}");
    }
}

/// `s3db-local-migrate` copies a `files` bucket key by key, as listed. Nothing
/// is at the key the secret was sealed for, so the run must say it wasn't
/// copied instead of passing over it.
#[tokio::test]
async fn a_secret_only_under_the_listed_key_is_reported_not_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let (src, dest) = (backend(&dir.path().join("a")), backend(&dir.path().join("b")));
    seed(&src).await;
    let (sealed, _) = src.get(SECRET).await.unwrap();
    let _ = src.put_cas(".conf/peer-tokens/zeta.json", sealed, None).await.unwrap();
    let _ = src.delete(SECRET).await.unwrap();
    let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);

    replica::sync(
        &src,
        &cipher(),
        &dest,
        Selection::default(),
        2,
        ReplicaFloor::Keep,
        &mut run,
    )
    .await
    .unwrap();

    assert_eq!(run.failures_total, 1, "{:?}", run.failures);
}
