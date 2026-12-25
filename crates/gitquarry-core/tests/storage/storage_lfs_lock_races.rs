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
    lfs_locks::create_lock(bucket, cipher, uid, PATH.into(), owner.into(), String::new())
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
