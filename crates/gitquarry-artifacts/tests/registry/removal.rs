//! Deleting versions and packages, down to what stays in the bucket: which
//! blobs go, what the owner gets back, and what a publish of the same bytes
//! running at the same time ends up with.

use gitquarry_artifacts::config::Limits;
use gitquarry_artifacts::domain::package::{self, NewPackageFile, NewPackageVersion};
use gitquarry_artifacts::domain::removal::{self, Removed, Target};
use gitquarry_artifacts::error::Refused;
use gitquarry_artifacts::storage::package::{self as records, PackageFile, PackageVersionMeta};
use gitquarry_artifacts::storage::reclaim::Removals;
use gitquarry_artifacts::storage::{blob, quota};
use gitquarry_wire::Uid;
use gitquarry_wire::artifacts::NamespaceOwner;
use s3db::{Backend, Cas, Collection, DeleteOutcome, ListPage, LocalBackend, LocalEngine, LocalParams};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const LIMITS: Limits = Limits {
    max_blob_bytes: 1 << 20,
    quota_bytes: 1 << 20,
    max_versions_per_package: 1000,
    max_packument_bytes: 64 << 20,
    max_concurrent_downloads: 16,
    max_concurrent_publishes: 4,
    download_idle_timeout_secs: 60,
};
const MARKS: Collection = Collection::new("artifacts/quota/reclaiming");

fn user(hex_digit: char) -> NamespaceOwner {
    NamespaceOwner::User(Uid::from(hex_digit.to_string().repeat(32)))
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Clone)]
struct Bucket {
    backend: Arc<dyn Backend>,
    cipher: Arc<s3db_crypto::Cipher>,
    removals: Arc<Removals>,
}

impl Bucket {
    fn new(root: &Path) -> Self {
        Bucket {
            backend: Arc::new(LocalBackend::new(&LocalParams::new(
                root.to_string_lossy(),
                LocalEngine::Redb,
            ))),
            cipher: Arc::new(s3db_crypto::Cipher::derive("test passphrase", &[29u8; s3db_crypto::SALT_LEN]).unwrap()),
            removals: Arc::default(),
        }
    }

    async fn publish(&self, owner: &NamespaceOwner, name: &str, version: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let source = tempfile::NamedTempFile::new()?;
        std::fs::write(source.path(), bytes)?;
        let new = NewPackageVersion {
            owner,
            version,
            files: vec![NewPackageFile {
                filename: "file.tgz",
                source: source.path(),
                sha256: None,
            }],
            format_metadata: serde_json::json!({ "readme": "é", "weight": 1.5, "count": -300 }),
            uploaded_by: "alice",
            guard: None,
        };
        package::publish_version(
            self.backend.as_ref(),
            &self.cipher,
            &self.removals,
            &LIMITS,
            "npm",
            name,
            new,
        )
        .await?;
        Ok(())
    }

    async fn delete_version(&self, owner: &NamespaceOwner, name: &str, version: &str) -> anyhow::Result<Removed> {
        let mut removed = Removed::default();
        let target = Target {
            owner,
            format: "npm",
            name,
        };
        let backend = self.backend.as_ref();
        removal::delete_version(backend, &self.cipher, &self.removals, &target, version, &mut removed).await?;
        Ok(removed)
    }

    async fn delete_package(&self, owner: &NamespaceOwner, name: &str) -> anyhow::Result<Removed> {
        let mut removed = Removed::default();
        let target = Target {
            owner,
            format: "npm",
            name,
        };
        removal::delete_package(
            self.backend.as_ref(),
            &self.cipher,
            &self.removals,
            &target,
            &mut removed,
        )
        .await?;
        Ok(removed)
    }

    async fn used(&self, owner: &NamespaceOwner) -> u64 {
        quota::used_bytes(self.backend.as_ref(), &self.cipher, owner)
            .await
            .unwrap()
    }

    /// The sealed size of what is stored under `prefix`.
    async fn stored(&self, prefix: &str) -> u64 {
        let listed = self.backend.list_prefix(prefix).await.unwrap();
        listed.iter().map(|(_, size)| size).sum()
    }

    async fn keys(&self, prefix: &str) -> Vec<String> {
        let listed = self.backend.list_prefix(prefix).await.unwrap();
        listed.into_iter().map(|(key, _)| key).collect()
    }

    async fn has_blob(&self, bytes: &[u8]) -> bool {
        blob::blob_exists(self.backend.as_ref(), &sha256(bytes)).await.unwrap()
    }

    #[track_caller]
    fn download(&self, bytes: &[u8]) -> impl Future<Output = ()> {
        let (this, expected) = (self.clone(), bytes.to_vec());
        async move {
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("blob");
            blob::download_blob(this.backend.as_ref(), &this.cipher, &sha256(&expected), &dest)
                .await
                .unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), expected);
        }
    }
}

fn refusal(result: &anyhow::Result<impl Sized>) -> Option<&Refused> {
    result.as_ref().err().and_then(|err| err.downcast_ref())
}

#[tokio::test]
async fn deleting_versions_gives_back_each_record_and_the_blob_with_its_last_user() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Bucket::new(dir.path());
    let alice = user('a');
    bucket.publish(&alice, "pkg", "1.0.0", b"same bytes").await.unwrap();
    bucket.publish(&alice, "pkg", "1.1.0", b"same bytes").await.unwrap();
    let records = bucket.stored("artifacts/pkg/npm/pkg/versions/").await;
    assert_eq!(bucket.used(&alice).await, records + 10);

    let first = bucket.delete_version(&alice, "pkg", "1.0.0").await.unwrap();
    assert_eq!(first.versions, ["1.0.0"]);
    assert!(!first.package);
    let left = bucket.stored("artifacts/pkg/npm/pkg/versions/").await;
    assert_eq!(first.freed_bytes, records - left);
    assert_eq!(bucket.used(&alice).await, left + 10);
    bucket.download(b"same bytes").await;

    let last = bucket.delete_version(&alice, "pkg", "1.1.0").await.unwrap();
    assert_eq!(last.freed_bytes, left + 10);
    assert_eq!(bucket.used(&alice).await, 0);
    assert!(!bucket.has_blob(b"same bytes").await);
    let (meta, _) = records::get_package(bucket.backend.as_ref(), &bucket.cipher, "npm", "pkg")
        .await
        .unwrap();
    assert_eq!(meta.unwrap().version_count, Some(0), "the package keeps its name");
    assert!(bucket.keys("artifacts/quota/reclaiming/").await.is_empty());

    let again = bucket.delete_version(&alice, "pkg", "1.1.0").await;
    assert_eq!(refusal(&again), Some(&Refused::NoSuchPackage));
}

#[tokio::test]
async fn deleting_a_package_leaves_only_what_others_use() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Bucket::new(dir.path());
    let (alice, bob) = (user('a'), user('b'));
    bucket.publish(&alice, "gone", "1.0.0", b"shared").await.unwrap();
    bucket.publish(&alice, "gone", "1.1.0", b"only here").await.unwrap();
    bucket.publish(&bob, "kept", "1.0.0", b"shared").await.unwrap();
    let bobs = bucket.used(&bob).await;
    let alices = bucket.used(&alice).await;

    let as_bob = bucket.delete_package(&bob, "gone").await;
    assert_eq!(refusal(&as_bob), Some(&Refused::NoSuchPackage));

    let removed = bucket.delete_package(&alice, "gone").await.unwrap();
    assert!(removed.package);
    assert_eq!(removed.versions, ["1.0.0", "1.1.0"]);
    assert_eq!(removed.freed_bytes, alices);
    assert_eq!(bucket.used(&alice).await, 0);
    assert_eq!(bucket.used(&bob).await, bobs);
    bucket.download(b"shared").await;
    assert!(!bucket.has_blob(b"only here").await);
    assert_eq!(
        bucket.keys("artifacts/pkg/").await,
        [
            "artifacts/pkg/npm/kept/versions/1.0.0.json",
            "artifacts/pkg/npm/meta/kept.json"
        ]
    );
    bucket.publish(&bob, "gone", "1.0.0", b"new owner").await.unwrap();
}

/// What that version uses is unknown, so no blob may go.
#[tokio::test]
async fn a_version_record_that_does_not_decrypt_keeps_every_blob() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Bucket::new(dir.path());
    let alice = user('a');
    bucket.publish(&alice, "pkg", "1.0.0", b"bytes").await.unwrap();
    let _ = bucket
        .backend
        .put_cas("artifacts/pkg/raw/odd/versions/1.0.json", b"garbage".to_vec(), None)
        .await
        .unwrap();

    let removed = bucket.delete_version(&alice, "pkg", "1.0.0").await.unwrap();
    assert_eq!(removed.versions, ["1.0.0"]);
    assert_eq!(bucket.used(&alice).await, 5, "the blob is still stored and paid for");
    bucket.download(b"bytes").await;
}

#[tokio::test]
async fn of_concurrent_deletes_of_one_version_one_gives_its_bytes_back() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Bucket::new(dir.path());
    let alice = user('a');
    bucket.publish(&alice, "pkg", "1.0.0", b"bytes").await.unwrap();
    bucket.publish(&alice, "other", "1.0.0", b"others").await.unwrap();
    let expected = bucket.stored("artifacts/pkg/npm/other/versions/").await + 6;

    // A `Removals` each, as two processes have.
    let deletes = (0..8).map(|_| {
        let racer = Bucket {
            removals: Arc::default(),
            ..bucket.clone()
        };
        let alice = alice.clone();
        tokio::spawn(async move { racer.delete_version(&alice, "pkg", "1.0.0").await.is_ok() })
    });
    let won = futures::future::join_all(deletes).await;
    assert_eq!(won.into_iter().filter(|won| *won.as_ref().unwrap()).count(), 1);
    assert_eq!(bucket.used(&alice).await, expected);
}

/// As a delete that stopped part-way leaves it.
#[tokio::test]
async fn a_package_being_deleted_takes_no_publish_until_the_delete_is_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Bucket::new(dir.path());
    let alice = user('a');
    bucket.publish(&alice, "pkg", "1.0.0", b"bytes").await.unwrap();
    let (backend, cipher) = (bucket.backend.as_ref(), &bucket.cipher);
    let (meta, etag) = records::get_package(backend, cipher, "npm", "pkg").await.unwrap();
    let mut meta = meta.unwrap();
    meta.deleting = true;
    let _ = records::put_package(backend, cipher, "npm", "pkg", &meta, etag.as_deref())
        .await
        .unwrap();

    let refused = bucket.publish(&alice, "pkg", "1.1.0", b"more").await;
    assert_eq!(refusal(&refused), Some(&Refused::PackageBeingDeleted));
    assert!(!bucket.has_blob(b"more").await);

    bucket.delete_package(&alice, "pkg").await.unwrap();
    assert_eq!(bucket.used(&alice).await, 0);
    bucket.publish(&alice, "pkg", "1.1.0", b"more").await.unwrap();
}

#[derive(Serialize)]
struct Mark {
    holder: u64,
    taken_at: u64,
}

#[tokio::test]
async fn the_mark_of_a_delete_that_died_stops_neither_a_publish_nor_a_delete() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Bucket::new(dir.path());
    let alice = user('a');
    let abandon = async || {
        let mark = Mark { holder: 7, taken_at: 1 };
        MARKS
            .put(bucket.backend.as_ref(), &bucket.cipher, &sha256(b"bytes"), &mark, None)
            .await
            .unwrap()
    };
    assert_eq!(abandon().await, Cas::Ok);
    bucket.publish(&alice, "pkg", "1.0.0", b"bytes").await.unwrap();
    assert_eq!(abandon().await, Cas::Ok, "the publish cleared it");
    bucket.delete_version(&alice, "pkg", "1.0.0").await.unwrap();
    assert_eq!(bucket.used(&alice).await, 0);
    assert!(!bucket.has_blob(b"bytes").await);
}

type Action = Pin<Box<dyn Future<Output = ()> + Send>>;

#[derive(Clone, Copy, PartialEq)]
enum Op {
    Get,
    Put,
    DeleteCas,
}

/// Runs an action once, right before the first `op` on a key that contains
/// `at`: what another request does in exactly that gap.
struct Interleaved {
    inner: Arc<dyn Backend>,
    op: Op,
    at: &'static str,
    action: Mutex<Option<Action>>,
    /// How often every package record was listed.
    registry_listings: AtomicUsize,
}

impl std::fmt::Debug for Interleaved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Interleaved")
    }
}

impl Interleaved {
    /// The object with an etag of its content, as on S3. The local engine
    /// counts writes and starts again once the key is deleted, so an object
    /// stored anew would get the etag of the one deleted before it.
    async fn read(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        let (body, etag) = self.inner.get(key).await?;
        let etag = etag.map(|etag| format!("{etag}-{}", sha256(&body)));
        Ok((body, etag))
    }

    /// The local engine's etag behind `etag`, `None` if the object changed.
    async fn local_etag(&self, key: &str, etag: &str) -> anyhow::Result<Option<String>> {
        let (_, current) = self.read(key).await?;
        let current = current.filter(|current| current == etag);
        Ok(current.and_then(|current| Some(current.split_once('-')?.0.to_string())))
    }

    async fn before(&self, op: Op, key: &str) {
        if op == self.op && key.contains(self.at) {
            let action = self.action.lock().unwrap().take();
            if let Some(action) = action {
                action.await;
            }
        }
    }
}

#[async_trait::async_trait]
impl Backend for Interleaved {
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.before(Op::Put, key).await;
        let Some(expected) = expected_etag else {
            return self.inner.put_cas(key, body, None).await;
        };
        match self.local_etag(key, expected).await? {
            Some(etag) => self.inner.put_cas(key, body, Some(&etag)).await,
            None => Ok(Cas::Conflict),
        }
    }
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.before(Op::Get, key).await;
        self.read(key).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<DeleteOutcome> {
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        self.before(Op::DeleteCas, key).await;
        match self.local_etag(key, expected_etag).await? {
            Some(etag) => self.inner.delete_cas(key, &etag).await,
            None => Ok(Cas::Conflict),
        }
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }
    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> anyhow::Result<ListPage> {
        if prefix == "artifacts/pkg/" {
            self.registry_listings.fetch_add(1, Ordering::Relaxed);
        }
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

fn interleaved(bucket: &Bucket, op: Op, at: &'static str, action: impl Future<Output = ()> + Send + 'static) -> Bucket {
    Bucket {
        backend: Arc::new(Interleaved {
            inner: Arc::clone(&bucket.backend),
            op,
            at,
            action: Mutex::new(Some(Box::pin(action))),
            registry_listings: AtomicUsize::new(0),
        }),
        ..bucket.clone()
    }
}

/// The publish finds the blob stored and paid for, and the only version that
/// uses it is deleted before the publish has written its own.
#[tokio::test]
async fn a_publish_that_reuses_a_blob_deleted_under_it_stores_and_pays_for_it_again() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Bucket::new(dir.path());
    let alice = user('a');
    bucket.publish(&alice, "pkg", "1.0.0", b"bytes").await.unwrap();

    let (other, owner) = (bucket.clone(), alice.clone());
    let racing = interleaved(&bucket, Op::Put, "/versions/2.0.0", async move {
        other.delete_version(&owner, "pkg", "1.0.0").await.unwrap();
        assert!(!other.has_blob(b"bytes").await, "nothing used it at that moment");
    });
    racing.publish(&alice, "pkg", "2.0.0", b"bytes").await.unwrap();

    bucket.download(b"bytes").await;
    let record = bucket.stored("artifacts/pkg/npm/pkg/versions/").await;
    assert_eq!(bucket.used(&alice).await, record + 5);
}

/// The other order: the version is written after the delete has read which
/// ones exist, and before it decides.
#[tokio::test]
async fn a_delete_keeps_a_blob_a_version_written_meanwhile_uses() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Bucket::new(dir.path());
    let alice = user('a');
    bucket.publish(&alice, "pkg", "1.0.0", b"bytes").await.unwrap();

    let other = bucket.clone();
    let racing = interleaved(&bucket, Op::Put, "quota/reclaiming/", async move {
        let version = PackageVersionMeta {
            version: "2.0.0".to_string(),
            files: vec![PackageFile {
                filename: "file.tgz".to_string(),
                sha256: sha256(b"bytes"),
                size: 5,
            }],
            ..Default::default()
        };
        let _ = records::put_package_version(other.backend.as_ref(), &other.cipher, "npm", "pkg", &version, None)
            .await
            .unwrap();
    });
    racing.delete_version(&alice, "pkg", "1.0.0").await.unwrap();
    bucket.download(b"bytes").await;
}

#[tokio::test]
async fn a_publish_into_a_package_deleted_under_it_is_withdrawn() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Bucket::new(dir.path());
    let alice = user('a');
    bucket.publish(&alice, "pkg", "1.0.0", b"bytes").await.unwrap();

    let (other, owner) = (bucket.clone(), alice.clone());
    let racing = interleaved(&bucket, Op::Put, "/versions/2.0.0", async move {
        other.delete_package(&owner, "pkg").await.unwrap();
    });
    let refused = racing.publish(&alice, "pkg", "2.0.0", b"bytes").await;
    assert_eq!(refusal(&refused), Some(&Refused::PackageBeingDeleted));
    assert_eq!(bucket.keys("artifacts/pkg/").await, Vec::<String>::new());
    assert_eq!(bucket.used(&alice).await, 0);
}

/// A client that gave up waiting sends its delete again and another process
/// takes it. The first one ends, and another namespace takes the name, at each
/// point where the second is about to read or remove something.
#[tokio::test]
async fn a_delete_overtaken_by_another_one_leaves_a_package_published_since_alone() {
    for (op, at) in [
        (Op::Get, "/pkg/versions/1.0.0"),
        (Op::DeleteCas, "/pkg/versions/1.0.0"),
        (Op::Get, "/tags/pkg"),
        (Op::DeleteCas, "/meta/pkg"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let bucket = Bucket::new(dir.path());
        let (alice, bob) = (user('a'), user('b'));
        bucket.publish(&alice, "pkg", "1.0.0", b"old").await.unwrap();

        let first = Bucket {
            removals: Arc::default(),
            ..bucket.clone()
        };
        let (owner, taker) = (alice.clone(), bob.clone());
        let second = interleaved(&bucket, op, at, async move {
            // The second may have removed the version already, or not.
            first.delete_package(&owner, "pkg").await.unwrap();
            first.publish(&taker, "pkg", "1.0.0", b"new").await.unwrap();
            let mut tags = records::PackageTags::default();
            tags.0.insert("latest".to_string(), "1.0.0".to_string());
            let _ = records::put_tags(first.backend.as_ref(), &first.cipher, "npm", "pkg", &tags, None)
                .await
                .unwrap();
        });
        let overtaken = second.delete_package(&alice, "pkg").await;
        assert_eq!(refusal(&overtaken), Some(&Refused::NoSuchPackage), "{at}");

        assert_eq!(
            bucket.keys("artifacts/pkg/").await,
            [
                "artifacts/pkg/npm/meta/pkg.json",
                "artifacts/pkg/npm/pkg/versions/1.0.0.json",
                "artifacts/pkg/npm/tags/pkg.json",
            ],
            "{at}"
        );
        bucket.download(b"new").await;
        assert_eq!(bucket.used(&alice).await, 0, "{at}");
        let record = bucket.stored("artifacts/pkg/npm/pkg/versions/").await;
        assert_eq!(bucket.used(&bob).await, record + 3, "{at}");
    }
}

#[tokio::test]
async fn a_version_delete_leaves_a_namespace_that_took_the_name_meanwhile_alone() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Bucket::new(dir.path());
    let (alice, bob) = (user('a'), user('b'));
    bucket.publish(&alice, "pkg", "1.0.0", b"old").await.unwrap();

    let other = Bucket {
        removals: Arc::default(),
        ..bucket.clone()
    };
    let (owner, taker) = (alice.clone(), bob.clone());
    let racing = interleaved(&bucket, Op::Get, "/pkg/versions/1.0.0", async move {
        other.delete_package(&owner, "pkg").await.unwrap();
        other.publish(&taker, "pkg", "1.0.0", b"new").await.unwrap();
    });
    let refused = racing.delete_version(&alice, "pkg", "1.0.0").await;
    assert_eq!(refusal(&refused), Some(&Refused::NoSuchPackage));
    bucket.download(b"new").await;
    assert_eq!(bucket.keys("artifacts/pkg/npm/pkg/versions/").await.len(), 1);
}

/// The delete comes while the publish, its version already stored, waits for
/// its blob to have no mark.
#[tokio::test]
async fn a_publish_whose_version_is_deleted_before_it_ends_does_not_succeed() {
    for whole_package in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let bucket = Bucket::new(dir.path());
        let alice = user('a');

        let (other, owner) = (bucket.clone(), alice.clone());
        let racing = interleaved(&bucket, Op::Get, "quota/reclaiming/", async move {
            if whole_package {
                other.delete_package(&owner, "pkg").await.unwrap();
            } else {
                other.delete_version(&owner, "pkg", "1.0.0").await.unwrap();
            }
        });
        let refused = racing.publish(&alice, "pkg", "1.0.0", b"bytes").await;
        assert_eq!(
            refusal(&refused),
            Some(&Refused::PackageBeingDeleted),
            "{whole_package}"
        );
        assert_eq!(
            bucket.keys("artifacts/pkg/npm/pkg/versions/").await,
            Vec::<String>::new()
        );
        assert!(!bucket.has_blob(b"bytes").await, "{whole_package}");
        assert_eq!(bucket.used(&alice).await, 0, "{whole_package}");
    }
}

/// The first delete of a process has to read every version before it takes a
/// mark; the ones after it only look for what changed.
#[tokio::test]
async fn a_process_that_knows_the_versions_lists_the_registry_once_per_delete() {
    let dir = tempfile::tempdir().unwrap();
    let plain = Bucket::new(dir.path());
    let counted = Arc::new(Interleaved {
        inner: Arc::clone(&plain.backend),
        op: Op::Get,
        at: "",
        action: Mutex::new(None),
        registry_listings: AtomicUsize::new(0),
    });
    let bucket = Bucket {
        backend: Arc::clone(&counted) as Arc<dyn Backend>,
        ..plain
    };
    let listings = || counted.registry_listings.swap(0, Ordering::Relaxed);
    let alice = user('a');
    for version in ["1.0.0", "1.1.0", "1.2.0", "1.3.0"] {
        bucket
            .publish(&alice, "pkg", version, version.as_bytes())
            .await
            .unwrap();
    }
    bucket.delete_version(&alice, "pkg", "1.0.0").await.unwrap();
    assert_eq!(listings(), 2);
    bucket.delete_version(&alice, "pkg", "1.1.0").await.unwrap();
    assert_eq!(listings(), 1);

    let other = Bucket {
        removals: Arc::default(),
        ..bucket.clone()
    };
    other.publish(&alice, "copy", "1.0.0", b"1.2.0").await.unwrap();
    bucket.delete_version(&alice, "pkg", "1.2.0").await.unwrap();
    assert_eq!(listings(), 2, "another process published since");
    bucket.download(b"1.2.0").await;
    assert!(!bucket.has_blob(b"1.1.0").await);
}

/// Publishes and deletes of the same bytes, by two owners and through two
/// `Removals`: whatever is left must be whole and paid for exactly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_storm_of_publishes_and_deletes_of_one_blob_loses_nothing_and_adds_up() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Bucket::new(dir.path());
    let owners = [user('a'), user('b')];
    let workers = (0..8).map(|worker: usize| {
        let owner = owners[worker % 2].clone();
        let bucket = Bucket {
            removals: if worker < 4 {
                Arc::clone(&bucket.removals)
            } else {
                Arc::default()
            },
            ..bucket.clone()
        };
        tokio::spawn(async move {
            let name = format!("pkg-{worker}");
            for round in 0..12 {
                bucket
                    .publish(&owner, &name, &format!("1.0.{round}"), b"bytes")
                    .await
                    .unwrap();
                if round % 4 != 3 {
                    bucket
                        .delete_version(&owner, &name, &format!("1.0.{round}"))
                        .await
                        .unwrap();
                } else {
                    bucket.download(b"bytes").await;
                    bucket.delete_package(&owner, &name).await.unwrap();
                }
            }
            if worker < 2 {
                bucket.publish(&owner, &name, "9.0.0", b"bytes").await.unwrap();
            }
        })
    });
    for worker in futures::future::join_all(workers).await {
        worker.unwrap();
    }
    bucket.download(b"bytes").await;
    for (worker, owner) in owners.iter().enumerate() {
        let record = bucket
            .stored(&format!("artifacts/pkg/npm/pkg-{worker}/versions/"))
            .await;
        assert_eq!(bucket.used(owner).await, record + 5);
        bucket.delete_package(owner, &format!("pkg-{worker}")).await.unwrap();
        assert_eq!(bucket.used(owner).await, 0);
    }
    assert!(!bucket.has_blob(b"bytes").await);
}

/// A version whose record went without its remover getting to claim anything
/// (it was killed right after), published again by the process that deletes
/// next or by another one.
#[tokio::test]
async fn a_version_republished_after_its_remover_died_keeps_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Bucket::new(dir.path());
    let other = Bucket {
        removals: Arc::default(),
        ..bucket.clone()
    };
    let alice = user('a');
    for (name, publisher) in [("own", &bucket), ("others", &other)] {
        let content = format!("new {name}");
        let old = format!("old {name}");
        bucket.publish(&alice, name, "1.0.0", old.as_bytes()).await.unwrap();
        bucket.publish(&alice, "copy", name, content.as_bytes()).await.unwrap();
        bucket.publish(&alice, "scratch", name, b"scratch").await.unwrap();
        // Reads every version, so `bucket` knows `name` as a user of `old`.
        bucket.delete_version(&alice, "scratch", name).await.unwrap();

        let record = format!("artifacts/pkg/npm/{name}/versions/1.0.0.json");
        assert_eq!(bucket.backend.delete(&record).await.unwrap().confirmed, 1);
        publisher
            .publish(&alice, name, "1.0.0", content.as_bytes())
            .await
            .unwrap();
        bucket.delete_version(&alice, "copy", name).await.unwrap();
        assert!(bucket.has_blob(content.as_bytes()).await, "published by {name}");
    }
}

#[tokio::test]
async fn a_claim_that_does_not_decrypt_stops_publishes_and_keeps_every_blob() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = Bucket::new(dir.path());
    let alice = user('a');
    bucket.publish(&alice, "pkg", "1.0.0", b"bytes").await.unwrap();
    let claim = "artifacts/quota/claim/current.json";
    let (_, etag) = bucket.backend.get(claim).await.unwrap();
    let _ = bucket
        .backend
        .put_cas(claim, b"garbage".to_vec(), etag.as_deref())
        .await
        .unwrap();

    let refused = bucket.publish(&alice, "pkg", "2.0.0", b"bytes").await.unwrap_err();
    assert!(format!("{refused:#}").contains("artifacts/quota/claim"), "{refused:#}");
    assert_eq!(
        bucket.keys("artifacts/pkg/npm/pkg/versions/2").await,
        Vec::<String>::new()
    );
    bucket.delete_version(&alice, "pkg", "1.0.0").await.unwrap();
    bucket.download(b"bytes").await;
}
