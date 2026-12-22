//! Backups taken while the instance is being written to: `refs.json`,
//! `packs.json` and the package records must never reach the backup without
//! the packs and blobs they name.

use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::report::{BackupRun, Outcome, Trigger};
use gitquarry_core::backup::{replica, snapshot};
use gitquarry_core::crypto::{Cipher, CompressionStrategy};
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::{backend, cipher};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const OLD_PACK: &str = "repos/r1/objects/pack/pack-aa.pack";
const NEW_PACK: &str = "repos/r1/objects/pack/pack-bb.pack";
const CATALOG: &str = "repos/r1/packs.json";
const REFS: &str = "repos/r1/refs.json";
const OLD_BLOB: &str = "artifacts/blobs/aaaa";
const NEW_BLOB: &str = "artifacts/blobs/bbbb";
const VERSION: &str = "artifacts/pkg/raw/tool/versions/1.0.0";

async fn put(b: &dyn Backend, c: &Cipher, key: &str, body: &[u8]) {
    let sealed = c.seal(key, body, CompressionStrategy::None).unwrap();
    let (_, etag) = b.get(key).await.unwrap();
    assert_eq!(b.put_cas(key, sealed, etag.as_deref()).await.unwrap(), Cas::Ok);
}

/// The plaintext at `key`; `None` if nothing is there.
async fn read(b: &dyn Backend, c: &Cipher, key: &str) -> Option<String> {
    let (sealed, etag) = b.get(key).await.unwrap();
    etag?;
    Some(String::from_utf8(c.open(key, &sealed).unwrap()).unwrap())
}

/// What happens to the live bucket the first time the backup reads `at`.
#[derive(Debug, Clone, Copy)]
enum Event {
    /// Objects written in the order a real writer does: what is named first,
    /// then what names it.
    Written(&'static [(&'static str, &'static str)]),
    /// A repack: the new pack lands, then the old one goes.
    Repacked,
    /// Every read of `at` fails.
    Unreadable,
}

/// The real backend with an [`Event`] in the middle of whoever reads it.
#[derive(Debug)]
struct Busy {
    inner: Arc<dyn Backend>,
    at: &'static str,
    event: Event,
    armed: AtomicBool,
}

impl Busy {
    fn over(inner: &Arc<dyn Backend>, at: &'static str, event: Event) -> Arc<dyn Backend> {
        Arc::new(Busy {
            inner: Arc::clone(inner),
            at,
            event,
            armed: AtomicBool::new(true),
        })
    }

    async fn reading(&self, key: &str) -> anyhow::Result<()> {
        if key != self.at {
            return Ok(());
        }
        match self.event {
            Event::Unreadable => anyhow::bail!("the store is having a bad day"),
            Event::Written(objects) if self.armed.swap(false, Ordering::SeqCst) => {
                for (key, body) in objects {
                    put(self.inner.as_ref(), &cipher(), key, body.as_bytes()).await;
                }
            }
            Event::Repacked if self.armed.swap(false, Ordering::SeqCst) => {
                put(self.inner.as_ref(), &cipher(), NEW_PACK, b"repacked").await;
                self.inner.delete(OLD_PACK).await?;
            }
            Event::Written(_) | Event::Repacked => {}
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Backend for Busy {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.reading(key).await?;
        self.inner.get(key).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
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
        self.reading(key).await?;
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct Buckets {
    live: Arc<dyn Backend>,
    backup: Arc<dyn Backend>,
    _dirs: [tempfile::TempDir; 2],
}

/// A live bucket with one repo and one package, and an empty backup.
///
/// The spare blobs and packs put `VERSION`, and then `CATALOG` and `REFS`, in
/// a later batch of four copies ([`replicate`]) than the object whose read
/// sets off the [`Event`]; in the same batch they could be read before it.
async fn buckets() -> Buckets {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let live = backend(dirs[0].path());
    live.put_cas(".conf/encryption.json", b"{\"salt\":\"abc\"}".to_vec(), None)
        .await
        .unwrap();
    for (key, body) in [
        (OLD_PACK, "old pack"),
        ("repos/r1/objects/pack/pack-ab.pack", "spare"),
        ("repos/r1/objects/pack/pack-ac.pack", "spare"),
        (CATALOG, "names aa"),
        (REFS, "names aa"),
        (OLD_BLOB, "old blob"),
        ("artifacts/blobs/abbb", "spare"),
        ("artifacts/blobs/accc", "spare"),
        (VERSION, "names aaaa"),
    ] {
        put(live.as_ref(), &cipher(), key, body.as_bytes()).await;
    }
    Buckets {
        live,
        backup: backend(dirs[1].path()),
        _dirs: dirs,
    }
}

async fn replicate(from: &Arc<dyn Backend>, to: &Arc<dyn Backend>) -> BackupRun {
    let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);
    replica::sync(from, to, Selection::default(), 1, &mut run)
        .await
        .unwrap();
    run.finish();
    run
}

const PUSH: Event = Event::Written(&[(NEW_PACK, "new pack"), (CATALOG, "names bb"), (REFS, "names bb")]);

#[tokio::test]
async fn a_push_during_a_replica_run_leaves_no_refs_without_their_pack() {
    let Buckets { live, backup, _dirs } = buckets().await;

    let run = replicate(&Busy::over(&live, OLD_PACK, PUSH), &backup).await;
    assert_eq!(run.outcome, Outcome::Ok, "{:?}", run.failures);
    for key in [CATALOG, REFS] {
        assert_eq!(read(backup.as_ref(), &cipher(), key).await.unwrap(), "names aa");
    }

    let run = replicate(&live, &backup).await;
    assert_eq!(run.outcome, Outcome::Ok, "{:?}", run.failures);
    for key in [CATALOG, REFS] {
        assert_eq!(read(backup.as_ref(), &cipher(), key).await.unwrap(), "names bb");
    }
    assert!(read(backup.as_ref(), &cipher(), NEW_PACK).await.is_some());
}

#[tokio::test]
async fn a_publish_during_a_replica_run_leaves_no_version_without_its_blob() {
    let Buckets { live, backup, _dirs } = buckets().await;
    let publish = Event::Written(&[(NEW_BLOB, "new blob"), (VERSION, "names bbbb")]);

    replicate(&Busy::over(&live, OLD_BLOB, publish), &backup).await;

    assert_eq!(read(backup.as_ref(), &cipher(), VERSION).await.unwrap(), "names aaaa");
}

#[tokio::test]
async fn a_push_during_a_snapshot_leaves_no_refs_without_their_pack() {
    let Buckets { live, backup, _dirs } = buckets().await;
    let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);

    let manifest = snapshot::capture(
        &Busy::over(&live, OLD_PACK, PUSH),
        &cipher(),
        &backup,
        &cipher(),
        "snap1",
        &[Class::Git],
        2,
        &mut run,
    )
    .await
    .unwrap();

    assert!(manifest.complete, "{:?}", run.failures);
    assert_eq!(manifest.objects, 5);
    for key in [CATALOG, REFS] {
        let captured = read(backup.as_ref(), &cipher(), &format!(".conf/backups/snap1/{key}")).await;
        assert_eq!(captured.unwrap(), "names aa");
    }
}

#[tokio::test]
async fn a_pack_the_replica_could_not_copy_withholds_the_new_catalog_and_refs() {
    for event in [Event::Unreadable, Event::Repacked] {
        let Buckets { live, backup, _dirs } = buckets().await;
        for key in [CATALOG, REFS] {
            put(backup.as_ref(), &cipher(), key, b"previous run").await;
        }
        backup
            .put_cas(".conf/encryption.json", b"{\"salt\":\"abc\"}".to_vec(), None)
            .await
            .unwrap();

        let run = replicate(&Busy::over(&live, OLD_PACK, event), &backup).await;

        assert_eq!(run.outcome, Outcome::Partial, "{event:?}");
        for key in [CATALOG, REFS] {
            assert!(
                run.failures
                    .iter()
                    .any(|line| line.starts_with(&format!("{key}: withheld"))),
                "{event:?}: {:?}",
                run.failures
            );
            assert_eq!(read(backup.as_ref(), &cipher(), key).await.unwrap(), "previous run");
        }
        assert!(read(backup.as_ref(), &cipher(), VERSION).await.is_some());

        let run = replicate(&live, &backup).await;
        assert_eq!(run.outcome, Outcome::Ok, "{event:?}: {:?}", run.failures);
        assert_eq!(read(backup.as_ref(), &cipher(), REFS).await.unwrap(), "names aa");
    }
}

#[tokio::test]
async fn a_pack_the_snapshot_could_not_capture_withholds_its_catalog_and_refs() {
    for event in [Event::Unreadable, Event::Repacked] {
        let Buckets { live, backup, _dirs } = buckets().await;
        let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);

        let manifest = snapshot::capture(
            &Busy::over(&live, OLD_PACK, event),
            &cipher(),
            &backup,
            &cipher(),
            "snap1",
            &[Class::Git],
            2,
            &mut run,
        )
        .await
        .unwrap();

        assert!(!manifest.complete, "{event:?}");
        for key in [CATALOG, REFS] {
            let captured = read(backup.as_ref(), &cipher(), &format!(".conf/backups/snap1/{key}")).await;
            assert_eq!(captured, None, "{event:?}: {:?}", run.failures);
        }
    }
}
