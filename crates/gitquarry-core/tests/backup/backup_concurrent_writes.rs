//! Backups taken while the instance is being written to: `refs.json`,
//! `packs.json`, a release's metadata and the package records must never reach
//! the backup without the packs, assets and blobs they name.

use gitquarry_core::backup::dest::Source;
use gitquarry_core::backup::inventory::{Class, Selection};
use gitquarry_core::backup::replica_floor::ReplicaFloor;
use gitquarry_core::backup::report::{BackupRun, Outcome, Trigger};
use gitquarry_core::backup::schedule::{self, Overrides};
use gitquarry_core::backup::{replica, snapshot};
use gitquarry_core::crypto::{Cipher, CompressionStrategy};
use gitquarry_core::storage::entities::ServerSettings;
use gitquarry_core::storage::remote::Manifest;
use gitquarry_core::storage::settings::put_settings;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::{backend, cipher, no_kept_objects};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const OLD_PACK: &str = "repos/r1/objects/pack/pack-aa.pack";
const NEW_PACK: &str = "repos/r1/objects/pack/pack-bb.pack";
const CATALOG: &str = "repos/r1/packs.json";
const REFS: &str = "repos/r1/refs.json";
const OLD_BLOB: &str = "artifacts/blobs/aaaa";
const NEW_BLOB: &str = "artifacts/blobs/bbbb";
const OLD_ASSET: &str = "repos/r1/releases/v1/assets/aa-tool.tgz";
const NEW_ASSET: &str = "repos/r1/releases/v1/assets/bb-tool.tgz";
const RELEASE: &str = "repos/r1/releases/v1/meta.json";
const VERSION: &str = "artifacts/pkg/raw/tool/versions/1.0.0";
const NEW_VERSION: &str = "artifacts/pkg/raw/tool/versions/2.0.0";
/// Listed after every package version.
const USAGE: &str = "artifacts/quota/usage/user-alice";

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

/// What happens to the live bucket while a backup runs.
#[derive(Debug, Clone, Copy)]
enum Event {
    /// `written` in order, then `deleted`, as a real writer does: what is
    /// named goes first when it is added and last when it is removed.
    Changed {
        written: &'static [(&'static str, &'static str)],
        deleted: &'static [&'static str],
    },
    /// Every read of the object fails.
    Unreadable,
}

#[derive(Debug, Clone, Copy)]
enum When {
    /// The first time the backup reads this key.
    Reading(&'static str),
    /// When the walk over the whole bucket asks for what follows this key.
    /// Listings come one key a page.
    ListingPast(&'static str),
    /// When a listing of the packs asks for what follows this one, also one key
    /// a page.
    ListingPacksPast(&'static str),
}

/// The real backend with an [`Event`] in the middle of whoever reads it.
#[derive(Debug)]
struct Busy {
    inner: Arc<dyn Backend>,
    when: When,
    event: Event,
    armed: AtomicBool,
}

impl Busy {
    fn over(inner: &Arc<dyn Backend>, when: When, event: Event) -> Arc<dyn Backend> {
        Arc::new(Busy {
            inner: Arc::clone(inner),
            when,
            event,
            armed: AtomicBool::new(true),
        })
    }

    async fn happen(&self) -> anyhow::Result<()> {
        match self.event {
            Event::Unreadable => anyhow::bail!("the store is having a bad day"),
            Event::Changed { written, deleted } if self.armed.swap(false, Ordering::SeqCst) => {
                for (key, body) in written {
                    put(self.inner.as_ref(), &cipher(), key, body.as_bytes()).await;
                }
                for key in deleted {
                    let _ = self.inner.delete(key).await?;
                }
            }
            Event::Changed { .. } => {}
        }
        Ok(())
    }

    async fn reading(&self, key: &str) -> anyhow::Result<()> {
        match self.when {
            When::Reading(at) if at == key => self.happen().await,
            _ => Ok(()),
        }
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

    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> anyhow::Result<s3db::ListPage> {
        let (walked, at) = match self.when {
            When::ListingPast(at) => ("", at),
            When::ListingPacksPast(at) => ("repos/r1/objects/pack/", at),
            When::Reading(_) => return self.inner.list_page(prefix, after, limit).await,
        };
        if prefix == walked && after == Some(at) {
            self.happen().await?;
        }
        self.inner.list_page(prefix, after, 1).await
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
/// sets off the [`Event`], and the walk
/// puts `RELEASE` there after `OLD_ASSET`; in the same batch they could be read before it.
async fn buckets() -> Buckets {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let live = backend(dirs[0].path());
    let _ = live
        .put_cas(".conf/encryption.json", b"{\"salt\":\"abc\"}".to_vec(), None)
        .await
        .unwrap();
    for (key, body) in [
        (OLD_PACK, "old pack"),
        ("repos/r1/objects/pack/pack-ab.pack", "spare"),
        ("repos/r1/objects/pack/pack-ac.pack", "spare"),
        (CATALOG, "names aa"),
        (REFS, "names aa"),
        (OLD_ASSET, "old asset"),
        (RELEASE, "names aa"),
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
    replica::sync(
        from,
        &cipher(),
        to,
        Selection::default(),
        1,
        ReplicaFloor::Keep,
        &mut run,
    )
    .await
    .unwrap();
    run.finish();
    run
}

const PUSH: Event = Event::Changed {
    written: &[(NEW_PACK, "new pack"), (CATALOG, "names bb"), (REFS, "names bb")],
    deleted: &[],
};
const REPACK: Event = Event::Changed {
    written: &[(NEW_PACK, "repacked")],
    deleted: &[OLD_PACK],
};

/// A repack that a walk standing between the two packs sees nothing of: the
/// new pack sorts before the page it asks for next, and the old one is gone
/// from it.
const UNSEEN_REPACK: (When, Event) = (
    When::ListingPast(OLD_PACK),
    Event::Changed {
        written: &[("repos/r1/objects/pack/pack-a0.pack", "repacked")],
        deleted: &["repos/r1/objects/pack/pack-ac.pack"],
    },
);

/// A bucket whose backup holds the refs of an earlier run.
async fn buckets_backed_up_before() -> Buckets {
    let buckets = buckets().await;
    for key in [CATALOG, REFS, RELEASE] {
        put(buckets.backup.as_ref(), &cipher(), key, b"previous run").await;
    }
    let _ = buckets
        .backup
        .put_cas(".conf/encryption.json", b"{\"salt\":\"abc\"}".to_vec(), None)
        .await
        .unwrap();
    buckets
}

fn assert_withheld(run: &BackupRun, key: &str) {
    assert!(
        run.failures
            .iter()
            .any(|line| line.starts_with(&format!("{key}: withheld"))),
        "{key}: {:?}",
        run.failures
    );
}

#[tokio::test]
async fn a_push_during_a_replica_run_leaves_no_refs_without_their_pack() {
    let Buckets { live, backup, _dirs } = buckets().await;

    let run = replicate(&Busy::over(&live, When::Reading(OLD_PACK), PUSH), &backup).await;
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
    let publish = Event::Changed {
        written: &[(NEW_BLOB, "new blob"), (NEW_VERSION, "names bbbb")],
        deleted: &[],
    };

    replicate(&Busy::over(&live, When::Reading(OLD_BLOB), publish), &backup).await;

    assert_eq!(read(backup.as_ref(), &cipher(), VERSION).await.unwrap(), "names aaaa");
    assert_eq!(read(backup.as_ref(), &cipher(), NEW_VERSION).await, None);
}

/// Its blobs are gone from the live bucket too, so the record alone would come
/// back from a restore as a version that can't be downloaded.
#[tokio::test]
async fn a_version_deleted_during_a_snapshot_is_not_in_it() {
    let deletion = Event::Changed {
        written: &[],
        deleted: &[VERSION, OLD_BLOB],
    };
    for classes in [&[Class::Entities][..], &[Class::Entities, Class::Lfs]] {
        let Buckets { live, backup, _dirs } = buckets().await;
        put(live.as_ref(), &cipher(), USAGE, b"usage").await;
        let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);

        let manifest = snapshot::capture(
            &Busy::over(&live, When::Reading(USAGE), deletion),
            &cipher(),
            &backup,
            &cipher(),
            "snap1",
            classes,
            1,
            &mut run,
        )
        .await
        .unwrap();

        assert!(manifest.complete, "{classes:?}: {:?}", run.failures);
        let captured = async |key: &str| read(backup.as_ref(), &cipher(), &format!(".conf/backups/snap1/{key}")).await;
        assert_eq!(captured(USAGE).await.unwrap(), "usage");
        assert_eq!(captured(VERSION).await, None, "{classes:?}");
    }
}

/// The version is stored again under the same name by the time its record is
/// written, but the one the run read needs a blob that went before the run
/// could copy it.
#[tokio::test]
async fn a_version_deleted_and_published_again_during_a_run_is_withheld() {
    let republish = Event::Changed {
        written: &[(NEW_BLOB, "new blob"), (VERSION, "names bbbb")],
        deleted: &[OLD_BLOB],
    };
    let Buckets { live, backup, _dirs } = buckets().await;
    let busy = Busy::over(&live, When::ListingPast(".conf/encryption.json"), republish);

    let run = replicate(&busy, &backup).await;
    assert_eq!(read(backup.as_ref(), &cipher(), OLD_BLOB).await, None);
    assert_eq!(read(backup.as_ref(), &cipher(), VERSION).await, None);
    assert_eq!(run.outcome, Outcome::Partial);
    assert_withheld(&run, VERSION);

    let run = replicate(&live, &backup).await;
    assert_eq!(run.outcome, Outcome::Ok, "{:?}", run.failures);
    assert_eq!(read(backup.as_ref(), &cipher(), VERSION).await.unwrap(), "names bbbb");
    assert!(read(backup.as_ref(), &cipher(), NEW_BLOB).await.is_some());
}

#[tokio::test]
async fn a_push_during_a_snapshot_leaves_no_refs_without_their_pack() {
    let Buckets { live, backup, _dirs } = buckets().await;
    let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);

    let manifest = snapshot::capture(
        &Busy::over(&live, When::Reading(OLD_PACK), PUSH),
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
    for (when, event) in [
        (When::Reading(OLD_PACK), Event::Unreadable),
        (When::Reading(OLD_PACK), REPACK),
        UNSEEN_REPACK,
    ] {
        let Buckets { live, backup, _dirs } = buckets_backed_up_before().await;

        let run = replicate(&Busy::over(&live, when, event), &backup).await;

        assert_eq!(run.outcome, Outcome::Partial, "{when:?} {event:?}");
        for key in [CATALOG, REFS] {
            assert_withheld(&run, key);
            assert_eq!(read(backup.as_ref(), &cipher(), key).await.unwrap(), "previous run");
        }
        for key in [VERSION, RELEASE] {
            assert!(
                read(backup.as_ref(), &cipher(), key)
                    .await
                    .unwrap()
                    .starts_with("names")
            );
        }

        let run = replicate(&live, &backup).await;
        assert_eq!(run.outcome, Outcome::Ok, "{when:?} {event:?}: {:?}", run.failures);
        assert_eq!(read(backup.as_ref(), &cipher(), REFS).await.unwrap(), "names aa");
    }
}

/// The packs beside the refs are listed while a repack replaces one, and the walk
/// comes by while another repack replaces that one: neither sees what holds the
/// objects, and the refs read the same all along.
#[tokio::test]
async fn refs_whose_packs_were_replaced_as_they_were_listed_are_withheld() {
    const FIRST: &str = "repos/r1/objects/pack/pack-a0.pack";
    let Buckets { live, backup, _dirs } = buckets_backed_up_before().await;
    put(live.as_ref(), &cipher(), "repos/r1/objects/pack/pack-9z.pack", b"spare").await;
    let _ = live.delete(CATALOG).await.unwrap();
    let (when, event) = UNSEEN_REPACK;
    let When::ListingPast(at) = when else {
        panic!("{when:?}");
    };
    let repacked = Busy::over(&live, When::ListingPacksPast(at), event);
    let again = Event::Changed {
        written: &[("repos/r1/objects/pack/pack-90.pack", "repacked again")],
        deleted: &[FIRST],
    };
    let busy = Busy::over(
        &repacked,
        When::ListingPast("repos/r1/objects/pack/pack-9z.pack"),
        again,
    );

    let run = replicate(&busy, &backup).await;

    assert_eq!(read(live.as_ref(), &cipher(), FIRST).await, None, "both repacks ran");
    assert_eq!(read(backup.as_ref(), &cipher(), FIRST).await, None);
    assert_withheld(&run, REFS);
    assert_eq!(read(backup.as_ref(), &cipher(), REFS).await.unwrap(), "previous run");
}

#[tokio::test]
async fn a_pack_the_snapshot_could_not_capture_withholds_its_catalog_and_refs() {
    for (when, event) in [
        (When::Reading(OLD_PACK), Event::Unreadable),
        (When::Reading(OLD_PACK), REPACK),
        UNSEEN_REPACK,
    ] {
        let Buckets { live, backup, _dirs } = buckets().await;
        let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);

        let manifest = snapshot::capture(
            &Busy::over(&live, when, event),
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

        assert!(!manifest.complete, "{when:?} {event:?}");
        for key in [CATALOG, REFS] {
            let captured = read(backup.as_ref(), &cipher(), &format!(".conf/backups/snap1/{key}")).await;
            assert_eq!(captured, None, "{when:?} {event:?}: {:?}", run.failures);
        }
    }
}

const UPLOAD: Event = Event::Changed {
    written: &[(NEW_ASSET, "new asset"), (RELEASE, "names aa and bb")],
    deleted: &[],
};

#[tokio::test]
async fn an_upload_during_a_replica_run_leaves_no_release_without_its_asset() {
    let Buckets { live, backup, _dirs } = buckets().await;

    let run = replicate(&Busy::over(&live, When::Reading(OLD_ASSET), UPLOAD), &backup).await;
    assert_eq!(run.outcome, Outcome::Ok, "{:?}", run.failures);
    assert_eq!(read(backup.as_ref(), &cipher(), RELEASE).await.unwrap(), "names aa");

    let run = replicate(&live, &backup).await;
    assert_eq!(run.outcome, Outcome::Ok, "{:?}", run.failures);
    assert_eq!(
        read(backup.as_ref(), &cipher(), RELEASE).await.unwrap(),
        "names aa and bb"
    );
    assert!(read(backup.as_ref(), &cipher(), NEW_ASSET).await.is_some());
}

#[tokio::test]
async fn an_upload_during_a_snapshot_leaves_no_release_without_its_asset() {
    let Buckets { live, backup, _dirs } = buckets().await;
    let mut run = BackupRun::starting("path:/tmp/replica", Trigger::Cli);

    let manifest = snapshot::capture(
        &Busy::over(&live, When::Reading(OLD_ASSET), UPLOAD),
        &cipher(),
        &backup,
        &cipher(),
        "snap1",
        &[Class::Releases],
        1,
        &mut run,
    )
    .await
    .unwrap();

    assert!(manifest.complete, "{:?}", run.failures);
    let captured = read(backup.as_ref(), &cipher(), &format!(".conf/backups/snap1/{RELEASE}")).await;
    assert_eq!(captured.unwrap(), "names aa");
}

#[tokio::test]
async fn an_asset_deleted_before_the_run_reaches_it_withholds_only_its_release() {
    let Buckets { live, backup, _dirs } = buckets_backed_up_before().await;
    let deletion = Event::Changed {
        written: &[(RELEASE, "names nothing")],
        deleted: &[OLD_ASSET],
    };

    let run = replicate(&Busy::over(&live, When::ListingPast(REFS), deletion), &backup).await;
    assert_eq!(run.outcome, Outcome::Partial);
    assert_withheld(&run, RELEASE);
    assert_eq!(read(backup.as_ref(), &cipher(), RELEASE).await.unwrap(), "previous run");
    assert_eq!(read(backup.as_ref(), &cipher(), REFS).await.unwrap(), "names aa");

    let run = replicate(&live, &backup).await;
    assert_eq!(run.outcome, Outcome::Ok, "{:?}", run.failures);
    assert_eq!(
        read(backup.as_ref(), &cipher(), RELEASE).await.unwrap(),
        "names nothing"
    );
}

#[tokio::test]
async fn retention_never_deletes_a_pack_while_its_replacement_fails_to_copy() {
    let Buckets { live, _dirs, .. } = buckets().await;
    let settings = ServerSettings {
        backup_snapshot: Some(false),
        backup_delete_grace_days: Some(0),
        ..Default::default()
    };
    let _ = put_settings(live.as_ref(), &settings, None, &cipher()).await.unwrap();
    let replica = tempfile::tempdir().unwrap();
    let dest = format!("path:{}", replica.path().display());
    let back_up = async |live: &Arc<dyn Backend>| {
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
                dest: Some(&dest),
                ..Overrides::default()
            },
            no_kept_objects,
        )
        .await
        .unwrap()
    };
    let run = back_up(&live).await;
    assert_eq!(run.outcome, Outcome::Ok, "{:?}", run.failures);

    for (key, body) in [(NEW_PACK, "repacked"), (CATALOG, "names bb"), (REFS, "names bb")] {
        put(live.as_ref(), &cipher(), key, body.as_bytes()).await;
    }
    let _ = live.delete(OLD_PACK).await.unwrap();
    // The first pass over an orphan only notes it; the second would delete it.
    for _ in 0..2 {
        let run = back_up(&Busy::over(&live, When::Reading(NEW_PACK), Event::Unreadable)).await;
        assert_eq!(run.outcome, Outcome::Partial, "{:?} {:?}", run.failures, run.error);
    }
    {
        let backup = backend(replica.path());
        assert_eq!(read(backup.as_ref(), &cipher(), REFS).await.unwrap(), "names aa");
        assert!(
            read(backup.as_ref(), &cipher(), OLD_PACK).await.is_some(),
            "the replica's refs name a pack that retention deleted"
        );
    }

    // Only refs that can be read tell retention that nothing needs the old pack.
    let refs = rmp_serde::to_vec_named(&Manifest::default()).unwrap();
    put(live.as_ref(), &cipher(), REFS, &refs).await;
    for _ in 0..2 {
        let run = back_up(&live).await;
        assert_eq!(run.outcome, Outcome::Ok, "{:?}", run.failures);
        assert!(run.kept.is_empty(), "{:?}", run.kept);
    }
    let backup = backend(replica.path());
    assert_eq!(read(backup.as_ref(), &cipher(), OLD_PACK).await, None);
}
