//! The blue/green deployment shares one s3db spool directory between two
//! live servers over the same bucket (`deploy/docker-compose.bluegreen.yml`).
//! That rests on s3db's spool giving each backend its own file, locked by
//! redb with an open-file-description lock, and on recovery adopting only
//! the files nobody holds. redb's lock conflicts between two handles in one
//! process exactly as between two processes, so two backends here stand in
//! for the two colours.

use gitquarry_core::config::{LocalEngine, LocalParams};
use gitquarry_core::storage::Backend;
use s3db::{LocalBackend, RecoveryReport, SpooledBackend};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

fn local(root: &Path) -> Arc<dyn Backend> {
    Arc::new(LocalBackend::new(&LocalParams::new(
        root.to_string_lossy(),
        LocalEngine::Redb,
    )))
}

fn spool_files(spool: &Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(spool)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        // Next to the queues there is an `order` directory, shared by them all.
        .filter(|path| path.is_file())
        .collect()
}

/// Backdates `path` past s3db's 60 s minimum orphan age (`spool.rs`).
fn age(path: &Path) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(600))
        .unwrap();
}

/// Blue's write is queued (its bucket is unreachable); green, starting on
/// the same spool, leaves it alone while blue runs, replays it exactly once
/// after blue exits, and removes the drained file.
#[tokio::test]
async fn a_live_instance_keeps_its_queued_writes_and_the_next_one_adopts_them_once_it_exits() {
    let dir = tempfile::tempdir().unwrap();
    let spool = dir.path().join("spool");
    // A bucket root under a regular file: every write fails, the way an
    // unreachable S3 endpoint leaves an intent in the spool.
    let blocker = dir.path().join("not-a-dir");
    std::fs::write(&blocker, b"").unwrap();
    let blue = SpooledBackend::new(local(&blocker.join("bucket")), &spool);
    assert!(blue.put_cas("k", b"queued".to_vec(), None).await.is_err());

    // Past s3db's minimum orphan age, so only the lock tells green that the
    // file is still blue's.
    let [blue_file] = spool_files(&spool).try_into().unwrap();
    age(&blue_file);

    let bucket = local(&dir.path().join("bucket"));
    let green = SpooledBackend::new(Arc::clone(&bucket), &spool);
    let report = green.recover_pending().await.unwrap();
    assert_eq!((report.still_pending, report.skipped_files), (0, 1));
    // s3db reads a missing key as empty with no etag.
    assert_eq!(
        bucket.get("k").await.unwrap().1,
        None,
        "replayed a live instance's write"
    );

    // Closing the database writes to it: green adopts a file only once it has
    // sat for the orphan age after its owner exited.
    drop(blue);
    age(&blue_file);
    let report = green.recover_pending().await.unwrap();
    assert_eq!(report.resolved, 1);
    assert_eq!(report.still_pending, 0);
    assert_eq!(bucket.get("k").await.unwrap().0, b"queued");
    assert!(!blue_file.exists(), "the drained file was left behind");

    assert_eq!(green.recover_pending().await.unwrap(), RecoveryReport::default());
}
