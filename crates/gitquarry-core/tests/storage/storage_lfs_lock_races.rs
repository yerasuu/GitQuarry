//! Unlocks that overlap: the slower one must not free a path somebody else has
//! locked since. And one the bucket refuses.

use gitquarry_core::storage::lfs_locks::{self, CreatedLock, LfsLock};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{backend, cipher, files_backend};
use s3db::{Cipher, DeleteOutcome};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

const PATH: &str = "art/a.psd";

/// The bucket it wraps with the etags S3 gives, which follow from the content.
#[derive(Debug)]
struct ContentEtags(Arc<dyn Backend>);

fn content_etag(body: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

impl ContentEtags {
    /// The wrapped bucket's etag of `key`, if `expected` is still the one here.
    async fn inner_etag(&self, key: &str, expected: Option<&str>) -> anyhow::Result<Result<Option<String>, Cas>> {
        let (body, etag) = self.0.get(key).await?;
        let now = etag.is_some().then(|| content_etag(&body));
        Ok(if now.as_deref() == expected {
            Ok(etag)
        } else {
            Err(Cas::Conflict)
        })
    }
}

#[async_trait::async_trait]
impl Backend for ContentEtags {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        let (body, etag) = self.0.get(key).await?;
        let etag = etag.map(|_| content_etag(&body));
        Ok((body, etag))
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        match self.inner_etag(key, expected_etag).await? {
            Ok(etag) => self.0.put_cas(key, body, etag.as_deref()).await,
            Err(conflict) => Ok(conflict),
        }
    }

    async fn delete(&self, key: &str) -> anyhow::Result<DeleteOutcome> {
        self.0.delete(key).await
    }

    async fn delete_cas(&self, key: &str, expected_etag: &str) -> anyhow::Result<Cas> {
        match self.inner_etag(key, Some(expected_etag)).await? {
            Ok(etag) => self.0.delete_cas(key, &etag.unwrap()).await,
            Err(conflict) => Ok(conflict),
        }
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<DeleteOutcome> {
        self.0.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.0.list_prefix(prefix).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.0.get_range(key, offset, len).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.0.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.0.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

async fn lock(bucket: &dyn Backend, cipher: &Cipher, uid: &Uid, owner: &str) -> CreatedLock {
    lfs_locks::create_lock(
        bucket,
        cipher,
        uid,
        PATH.into(),
        owner.into(),
        Uid::from(owner.to_string()),
        String::new(),
    )
    .await
    .unwrap()
}

async fn granted(bucket: &dyn Backend, cipher: &Cipher, uid: &Uid, owner: &str) -> LfsLock {
    match lock(bucket, cipher, uid, owner).await {
        CreatedLock::Created(lock) => lock,
        CreatedLock::Held(held) => panic!("{PATH} is held by {}", held.owner),
    }
}

/// The key of the claim on the one path locked in `uid`.
async fn claim_key(bucket: &dyn Backend, uid: &Uid) -> String {
    let claims = bucket
        .list_prefix(&format!("repos/{uid}/lfs-lock-paths/"))
        .await
        .unwrap();
    assert_eq!(claims.len(), 1, "{claims:?}");
    claims[0].0.clone()
}

/// On a local bucket the claim of the next lock must not get the etag of the one
/// deleted before it.
#[tokio::test]
async fn an_unlock_overtaken_by_another_leaves_the_next_lock_alone() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    overtaken_unlock(Arc::new(ContentEtags(backend(&at("s3"))))).await;
    overtaken_unlock(backend(&at("redb"))).await;
    overtaken_unlock(files_backend(&at("files"))).await;
}

async fn overtaken_unlock(bucket: Arc<dyn Backend>) {
    let (cipher, uid) = (cipher(), Uid::new());
    let alices = granted(bucket.as_ref(), &cipher, &uid, "alice").await;
    let key = claim_key(bucket.as_ref(), &uid).await;
    let (other, others_cipher, others_uid, id) = (Arc::clone(&bucket), Arc::clone(&cipher), uid.clone(), alices.id);
    let busy = Interrupted::new(Arc::clone(&bucket), Before::Delete, key, async move {
        let (alices, _) = lfs_locks::get_lock(other.as_ref(), &others_cipher, &others_uid, id)
            .await
            .unwrap();
        lfs_locks::delete_lock(other.as_ref(), &others_cipher, &others_uid, &alices.unwrap())
            .await
            .unwrap();
        granted(other.as_ref(), &others_cipher, &others_uid, "bob").await;
    });

    lfs_locks::delete_lock(&busy, &cipher, &uid, &alices).await.unwrap();

    assert!(busy.happened().await);
    let CreatedLock::Held(held) = lock(bucket.as_ref(), &cipher, &uid, "carol").await else {
        panic!("carol got a path bob holds");
    };
    assert_eq!(held.owner, "bob");
}

#[tokio::test]
async fn an_unlock_whose_record_the_bucket_keeps_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = backend(dir.path());
    let (cipher, uid) = (cipher(), Uid::new());
    let held = granted(bucket.as_ref(), &cipher, &uid, "alice").await;
    let refusing = Undeletable::over(Arc::clone(&bucket), &format!("repos/{uid}/lfs-locks/{}", held.id));

    let refused = lfs_locks::delete_lock(refusing.as_ref(), &cipher, &uid, &held).await;

    assert!(refused.is_err());
    lfs_locks::delete_lock(bucket.as_ref(), &cipher, &uid, &held)
        .await
        .unwrap();
}

async fn lock_path(bucket: &dyn Backend, cipher: &Cipher, uid: &Uid, path: &str) -> LfsLock {
    let made = lfs_locks::create_lock(
        bucket,
        cipher,
        uid,
        path.into(),
        "alice".into(),
        Uid::new(),
        String::new(),
    )
    .await;
    match made.unwrap() {
        CreatedLock::Created(lock) => lock,
        CreatedLock::Held(held) => panic!("{path} is held by lock {}", held.id),
    }
}

/// Leaves the counter as a restore of an earlier release did.
async fn rewind_counter(bucket: &dyn Backend, cipher: &Cipher, uid: &Uid, next: u64) {
    let locks = lfs_locks::lfs_locks_collection(uid);
    let (_, etag) = locks
        .get::<serde_json::Value>(bucket, cipher, "_counter")
        .await
        .unwrap();
    assert!(etag.is_some());
    let rewound = serde_json::json!({ "next": next });
    let _ = locks
        .put(bucket, cipher, "_counter", &rewound, etag.as_deref())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_lock_goes_past_the_ids_a_rewound_counter_forgot() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = backend(dir.path());
    let (cipher, uid) = (cipher(), Uid::new());
    // Two digits, since the bucket lists 10 before 9.
    for id in 1..=10 {
        let made = lock_path(bucket.as_ref(), &cipher, &uid, &format!("old/{id}")).await;
        assert_eq!(made.id, id);
    }
    rewind_counter(bucket.as_ref(), &cipher, &uid, 2).await;

    let paths: Vec<_> = (0..4).map(|n| format!("new/{n}")).collect();
    let made = paths.iter().map(|path| lock_path(bucket.as_ref(), &cipher, &uid, path));
    let made = futures::future::join_all(made).await;

    let mut ids: Vec<_> = made.iter().map(|lock| lock.id).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 4, "{ids:?}");
    assert!(ids[0] > 10, "{ids:?}");
    let locks = lfs_locks::list_locks(&bucket, &cipher, &uid).await.unwrap();
    assert_eq!(locks.len(), 14);
    for (lock, id) in locks.iter().zip(1..=10) {
        assert_eq!((lock.id, &lock.path), (id, &format!("old/{id}")));
    }
}

/// A restore can bring a path's claim back without the lock it names, whose id
/// is then given out again, to that same path here.
#[tokio::test]
async fn a_lock_whose_id_a_stale_claim_already_names_gets_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = backend(dir.path());
    let (cipher, uid) = (cipher(), Uid::new());
    let lost = granted(bucket.as_ref(), &cipher, &uid, "alice").await;
    let key = claim_key(bucket.as_ref(), &uid).await;
    for (record, _size) in bucket.list_prefix(&format!("repos/{uid}/lfs-locks/")).await.unwrap() {
        let _ = bucket.delete(&record).await.unwrap();
    }
    let (stale, seen) = bucket.get(&key).await.unwrap();

    let bobs = granted(bucket.as_ref(), &cipher, &uid, "bob").await;

    assert_eq!(bobs.id, lost.id);
    let CreatedLock::Held(held) = lock(bucket.as_ref(), &cipher, &uid, "carol").await else {
        panic!("carol got a path bob holds");
    };
    assert_eq!((held.id, held.owner.as_str()), (bobs.id, "bob"));
    // Somebody who read the claim while it was stale must not take it over now.
    let overtaken = bucket.put_cas(&key, stale, seen.as_deref()).await.unwrap();
    assert_eq!(overtaken, Cas::Conflict);
}

/// Whoever still has the id of a lock released long ago must not be able to
/// release somebody else's with it.
#[tokio::test]
async fn a_rewound_counter_does_not_give_out_the_id_of_a_released_lock() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = backend(dir.path());
    let (cipher, uid) = (cipher(), Uid::new());
    for id in 1..=5 {
        let released = lock_path(bucket.as_ref(), &cipher, &uid, PATH).await;
        assert_eq!(released.id, id);
        lfs_locks::delete_lock(bucket.as_ref(), &cipher, &uid, &released)
            .await
            .unwrap();
    }
    rewind_counter(bucket.as_ref(), &cipher, &uid, 2).await;

    let first = lock_path(bucket.as_ref(), &cipher, &uid, PATH).await;
    let second = lock_path(bucket.as_ref(), &cipher, &uid, "art/b.psd").await;

    assert_eq!((first.id, second.id), (6, 7));
}
