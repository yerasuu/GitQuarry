//! `Remote::purge_expired_trash`, the purge nobody confirms: what it deletes,
//! and every record it must keep because its age or its state is in doubt.

use gitquarry_core::storage::audit::format_unix_secs;
use gitquarry_core::storage::remote::*;
use gitquarry_core::storage::{Backend, Cas, get_json, put_json};
use gitquarry_test_support::{backend, cipher};
use s3db::{CacheConfig, CachedBackend};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const PREFIX: &str = "repos/trash-retention-uid";
const TAG: &str = "v1";
const ORIGIN: &str = "mirror:m1";
/// When the fixture's record was deleted; the release is a day older.
const DELETED_AT: u64 = 1_790_000_000;
const DAY: u64 = 24 * 60 * 60;
const CUTOFF: u64 = DELETED_AT + 1;

const CAUSE: TrashCause<'static> = TrashCause {
    deleted_by: ORIGIN,
    reason: "deleted on the forge",
    origin: ORIGIN,
};

struct Fixture {
    _bucket: tempfile::TempDir,
    dir: tempfile::TempDir,
    store: Arc<dyn Backend>,
}

fn remote(store: &Arc<dyn Backend>) -> Remote {
    Remote::new(store.clone(), PREFIX.to_string(), cipher())
}

fn key(id: &TrashId) -> String {
    format!("{PREFIX}/release-trash/{id}.json")
}

impl Fixture {
    fn new() -> Fixture {
        let bucket = tempfile::tempdir().unwrap();
        Fixture {
            store: backend(bucket.path()),
            _bucket: bucket,
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn remote(&self) -> Remote {
        remote(&self.store)
    }

    /// A release of [`TAG`] with one asset, `app-object`, trashed at
    /// [`DELETED_AT`]; `edit` then changes the stored record. The id keeps the
    /// second it was deleted in.
    async fn trashed(&self, edit: impl Fn(&mut Value)) -> TrashId {
        let remote = self.remote();
        let source = self.dir.path().join("source");
        tokio::fs::write(&source, b"asset bytes").await.unwrap();
        remote.upload_asset(TAG, "app-object", &source).await.unwrap();
        let before = format_unix_secs(DELETED_AT - DAY);
        let release = ReleaseMeta {
            tag: TAG.to_string(),
            created_at: before.clone(),
            updated_at: Some(DELETED_AT - DAY),
            assets: vec![AssetMeta {
                filename: "app.bin".to_string(),
                size: 11,
                sha256: "0".repeat(64),
                uploaded_at: before,
                uploaded_by: "alice".to_string(),
                signature: None,
                signature_verified: false,
                object: Some("app-object".to_string()),
            }],
            ..Default::default()
        };
        assert_eq!(remote.put_release(&release, None).await.unwrap(), Cas::Ok);
        let now = remote.trash_release(TAG, CAUSE).await.unwrap();
        let (mut record, _): (Value, _) = get_json(self.store.as_ref(), &key(&now), &cipher()).await.unwrap();
        let _ = self.store.delete(&key(&now)).await.unwrap();
        record["deleted_at"] = json!(DELETED_AT);
        edit(&mut record);
        let id: TrashId = format!("7631-{DELETED_AT}").parse().unwrap();
        self.put_record(&id, &record).await;
        id
    }

    async fn put_record(&self, id: &TrashId, record: &Value) {
        let written = put_json(self.store.as_ref(), &key(id), record, None, &cipher()).await;
        assert_eq!(written.unwrap(), Cas::Ok);
    }

    async fn record(&self, id: &TrashId) -> (Value, Option<String>) {
        get_json(self.store.as_ref(), &key(id), &cipher()).await.unwrap()
    }

    async fn has_bytes(&self) -> bool {
        let dest = self.dir.path().join("download");
        self.remote().download_asset(TAG, "app-object", &dest).await.is_ok()
    }
}

#[tokio::test]
async fn a_record_past_the_cutoff_is_purged_with_its_bytes() {
    let f = Fixture::new();
    let id = f.trashed(|_| {}).await;
    assert_eq!(
        f.remote().trash_older_than(CUTOFF).await.unwrap(),
        std::slice::from_ref(&id)
    );

    let purged = f.remote().purge_expired_trash(&id, ORIGIN, CUTOFF).await.unwrap();

    assert_eq!(purged.expect("nothing purged").meta.tag, TAG);
    assert!(!f.has_bytes().await);
    assert_eq!(f.record(&id).await.1, None);
    assert!(f.remote().trash_older_than(CUTOFF).await.unwrap().is_empty());
    let again = f.remote().purge_expired_trash(&id, ORIGIN, CUTOFF).await.unwrap();
    assert!(again.is_none());
}

#[tokio::test]
async fn a_half_purged_record_is_finished() {
    let f = Fixture::new();
    let id = f.trashed(|r| r["status"] = json!("Purging")).await;
    let purged = f.remote().purge_expired_trash(&id, ORIGIN, CUTOFF).await.unwrap();
    assert!(purged.is_some());
    assert!(!f.has_bytes().await);
}

/// Each edit leaves the record's age or state in doubt, or makes it somebody
/// else's to purge; the record and its bytes must come out untouched.
#[tokio::test]
async fn a_record_in_doubt_is_kept_as_it_was() {
    let later = format_unix_secs(DELETED_AT + 1);
    type Edit = Box<dyn Fn(&mut Value)>;
    let cases: Vec<(&str, Edit)> = vec![
        (
            "no deleted_at",
            Box::new(|r| drop(r.as_object_mut().unwrap().remove("deleted_at"))),
        ),
        ("deleted at the cutoff", Box::new(|r| r["deleted_at"] = json!(CUTOFF))),
        (
            "deleted in the future",
            Box::new(|r| r["deleted_at"] = json!(DELETED_AT + 900 * DAY)),
        ),
        (
            "the id says later",
            Box::new(|r| r["deleted_at"] = json!(DELETED_AT - 64)),
        ),
        ("deleted before it was created", {
            let later = later.clone();
            Box::new(move |r| r["meta"]["created_at"] = json!(later))
        }),
        ("deleted before an asset was uploaded", {
            Box::new(move |r| r["meta"]["assets"][0]["uploaded_at"] = json!(later))
        }),
        (
            "deleted before it was edited",
            Box::new(|r| r["meta"]["updated_at"] = json!(DELETED_AT + 1)),
        ),
        (
            "an unreadable creation date",
            Box::new(|r| r["meta"]["created_at"] = json!("yesterday")),
        ),
        ("another mirror's", Box::new(|r| r["origin"] = json!("mirror:m2"))),
        ("a user's", Box::new(|r| r["origin"] = json!("alice"))),
        ("of no origin", Box::new(|r| r["origin"] = json!(""))),
        ("restored", Box::new(|r| r["status"] = json!("Restored"))),
        ("being restored", Box::new(|r| r["status"] = json!("Restoring"))),
        ("a later version's status", Box::new(|r| r["status"] = json!("Frozen"))),
        ("a later version's kind", Box::new(|r| r["kind"] = json!("Bundle"))),
    ];
    for (why, edit) in cases {
        let f = Fixture::new();
        let id = f.trashed(edit).await;
        let before = f.record(&id).await;

        let purged = f.remote().purge_expired_trash(&id, ORIGIN, CUTOFF).await.unwrap();

        assert!(purged.is_none(), "{why}: purged");
        assert_eq!(f.record(&id).await, before, "{why}: the record changed");
        assert!(f.has_bytes().await, "{why}: the bytes are gone");
    }
}

/// A restore whose record update was lost leaves the record trashed while the
/// live release lists its objects again.
#[tokio::test]
async fn bytes_a_live_release_lists_again_are_kept() {
    let f = Fixture::new();
    let id = f.trashed(|_| {}).await;
    let entry = f.remote().list_release_trash(Some(TAG)).await.unwrap().remove(0);
    assert_eq!(f.remote().put_release(&entry.record.meta, None).await.unwrap(), Cas::Ok);

    f.remote().purge_expired_trash(&id, ORIGIN, CUTOFF).await.unwrap();

    assert!(f.has_bytes().await, "the live release lost its asset");
}

#[tokio::test]
async fn bytes_another_process_has_just_listed_again_are_kept() {
    let f = Fixture::new();
    let id = f.trashed(|_| {}).await;
    let entry = f.remote().list_release_trash(Some(TAG)).await.unwrap().remove(0);
    let server: Arc<dyn Backend> = Arc::new(CachedBackend::new(Arc::clone(&f.store), CacheConfig::default()));
    assert_eq!(remote(&server).get_release(TAG).await.unwrap().1, None);
    assert_eq!(f.remote().put_release(&entry.record.meta, None).await.unwrap(), Cas::Ok);

    remote(&server).purge_expired_trash(&id, ORIGIN, CUTOFF).await.unwrap();

    assert!(f.has_bytes().await, "the live release lost its asset");
}

#[tokio::test]
async fn a_record_that_does_not_open_is_an_error_and_is_kept() {
    let f = Fixture::new();
    let id = f.trashed(|_| {}).await;
    let (mut sealed, etag) = f.store.get(&key(&id)).await.unwrap();
    let last = sealed.len() - 1;
    sealed[last] ^= 0x01;
    assert_eq!(
        f.store.put_cas(&key(&id), sealed, etag.as_deref()).await.unwrap(),
        Cas::Ok
    );

    assert!(f.remote().purge_expired_trash(&id, ORIGIN, CUTOFF).await.is_err());

    assert!(f.has_bytes().await);
    assert!(f.store.get(&key(&id)).await.unwrap().1.is_some());
}

/// The purge can't tell what another record of the tag holds, so it deletes
/// nothing; a record it left claimed would be refused by every restore.
#[tokio::test]
async fn a_purge_that_cannot_read_what_to_keep_leaves_the_record_restorable() {
    let f = Fixture::new();
    let id = f.trashed(|_| {}).await;
    let unreadable = key(&format!("7631-{}", DELETED_AT + 5).parse().unwrap());
    let junk = b"not a sealed record".to_vec();
    assert_eq!(f.store.put_cas(&unreadable, junk, None).await.unwrap(), Cas::Ok);
    let before = f.record(&id).await;

    assert!(f.remote().purge_expired_trash(&id, ORIGIN, CUTOFF).await.is_err());
    assert_eq!(f.record(&id).await, before);
    assert!(f.remote().purge_trashed(&id).await.is_err());
    assert_eq!(f.record(&id).await, before);

    assert_eq!(f.remote().restore_release(&id).await.unwrap(), Cas::Ok);
    assert!(f.has_bytes().await);
}

/// The real backend, except that the first write of a trash record, which is
/// the purge claiming it, finds that a restore got there first.
#[derive(Debug)]
struct RestoreBeforeClaim {
    inner: Arc<dyn Backend>,
    armed: AtomicBool,
    id: TrashId,
}

#[async_trait::async_trait]
impl Backend for RestoreBeforeClaim {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }

    async fn put_cas(&self, written: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        if written == key(&self.id) && self.armed.swap(false, Ordering::SeqCst) {
            assert_eq!(remote(&self.inner).restore_release(&self.id).await.unwrap(), Cas::Ok);
        }
        self.inner.put_cas(written, body, expected_etag).await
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
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn a_restore_that_lands_before_the_claim_wins() {
    let f = Fixture::new();
    let id = f.trashed(|_| {}).await;
    let racing: Arc<dyn Backend> = Arc::new(RestoreBeforeClaim {
        inner: f.store.clone(),
        armed: AtomicBool::new(true),
        id: id.clone(),
    });

    let purged = remote(&racing).purge_expired_trash(&id, ORIGIN, CUTOFF).await.unwrap();

    assert!(purged.is_none());
    assert_eq!(f.record(&id).await.0["status"], json!("Restored"));
    let (live, etag) = f.remote().get_release(TAG).await.unwrap();
    assert!(etag.is_some() && live.assets.len() == 1);
    assert!(f.has_bytes().await, "the restored release lost its asset");
}
