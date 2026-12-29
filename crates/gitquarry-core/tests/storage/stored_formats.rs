//! Streams as releases up to 0.7.0 sealed them: read as they are, sealed again
//! only by the contract step, and out of reach of those releases afterwards.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use gitquarry_core::maintenance::lfs::lfs_stats;
use gitquarry_core::migrations::{
    self, CURRENT_DATA_VERSION, Migration, Outcome, PREVIOUS_RELEASE_REVISION, STREAM_READER_FLOOR, Step,
};
use gitquarry_core::storage::Backend;
use gitquarry_core::storage::remote::Remote;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::backend;
use s3db_crypto::{Cipher, CipherAlgorithm, CompressionStrategy, SealedLayout};
use std::sync::Arc;

const KEY: [u8; 32] = [1; 32];
const OID: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
const CONTENT: &[u8] = b"an object pushed to 0.7.0";

struct Bucket {
    dir: tempfile::TempDir,
    backend: Arc<dyn Backend>,
    cipher: Arc<Cipher>,
    uid: Uid,
}

impl Bucket {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Bucket {
            backend: backend(&dir.path().join("bucket")),
            cipher: Arc::new(Cipher::from_key(&KEY, CipherAlgorithm::XChaCha20Poly1305)),
            uid: Uid::new(),
            dir,
        }
    }

    fn remote(&self) -> Remote {
        Remote::new(
            Arc::clone(&self.backend),
            format!("repos/{}", self.uid),
            Arc::clone(&self.cipher),
        )
    }

    async fn upload(&self) -> String {
        let source = self.dir.path().join("source");
        std::fs::write(&source, CONTENT).unwrap();
        self.remote().upload_lfs_object(OID, &source).await.unwrap();
        let listed = self
            .backend
            .list_prefix(&format!("repos/{}/lfs/", self.uid))
            .await
            .unwrap();
        let [(key, _)] = listed.as_slice() else {
            panic!("{listed:?}");
        };
        key.clone()
    }

    async fn replace(&self, key: &str, sealed: Vec<u8>) {
        let (_, etag) = self.backend.get(key).await.unwrap();
        let _ = self.backend.put_cas(key, sealed, etag.as_deref()).await.unwrap();
    }

    /// Leaves the bucket as 0.7.0 does after the same upload, and returns the
    /// object's key.
    async fn uploaded_by_the_previous_release(&self) -> String {
        let key = self.upload().await;
        self.replace(&key, seal_unbound(&key, CONTENT)).await;
        let _ = self.backend.delete(".conf/data-version.json").await.unwrap();
        key
    }

    async fn download(&self) -> Vec<u8> {
        let dest = self.dir.path().join("dest");
        self.remote().download_lfs_object(OID, &dest).await.unwrap();
        std::fs::read(&dest).unwrap()
    }

    async fn layout(&self, key: &str) -> SealedLayout {
        let (sealed, _) = self.backend.get(key).await.unwrap();
        Cipher::sealed_format(&sealed).unwrap().layout
    }

    /// The revision the bucket is at and its reader floor.
    async fn revision(&self) -> (u32, u32) {
        let stored = migrations::stored_version(self.backend.as_ref(), &self.cipher)
            .await
            .unwrap();
        (stored.version, stored.min_reader)
    }
}

/// `Cipher::seal_stream` as s3db 0.6.1, which 0.7.0 pins, has it.
fn seal_unbound(key: &str, plain: &[u8]) -> Vec<u8> {
    let cipher = XChaCha20Poly1305::new(&KEY.into());
    let mut sealed = [b"GQCSTRM1".as_slice(), &(plain.len() as u64).to_le_bytes()].concat();
    for (index, chunk) in plain.chunks(4 * 1024 * 1024).enumerate() {
        let nonce = [index as u8; 24];
        let aad = format!("{key}\0stream\0{}\0{index}", plain.len());
        let payload = Payload {
            msg: chunk,
            aad: aad.as_bytes(),
        };
        let ciphertext = cipher.encrypt(&XNonce::from(nonce), payload).unwrap();
        sealed.extend((ciphertext.len() as u32).to_le_bytes());
        sealed.extend(nonce);
        sealed.extend(ciphertext);
    }
    sealed
}

/// Of `stored-formats` among those that ran.
fn outcome_in<'a>(ran: &'a [(&Migration, Outcome)]) -> &'a Outcome {
    &ran.iter()
        .find(|(migration, _)| migration.name == "stored-formats")
        .unwrap()
        .1
}

async fn sealed_bytes(bucket: &Bucket, key: &str) -> Vec<u8> {
    bucket.backend.get(key).await.unwrap().0
}

#[tokio::test]
async fn a_start_reads_what_the_previous_release_stored_and_leaves_it_alone() {
    let bucket = Bucket::new();
    let key = bucket.uploaded_by_the_previous_release().await;
    let before = sealed_bytes(&bucket, &key).await;

    migrations::run_pending(&bucket.backend, &bucket.cipher, Step::Rolling)
        .await
        .unwrap();

    assert_eq!(bucket.download().await, CONTENT);
    assert_eq!(sealed_bytes(&bucket, &key).await, before);
    assert_eq!(bucket.revision().await, (PREVIOUS_RELEASE_REVISION, 0));
    let waiting = migrations::awaiting_contract(bucket.backend.as_ref(), &bucket.cipher)
        .await
        .unwrap();
    assert_eq!(
        waiting.iter().map(|m| m.name).collect::<Vec<_>>(),
        ["stored-formats", "token-permissions"]
    );
}

#[tokio::test]
async fn the_contract_step_seals_it_again_and_shuts_the_previous_release_out() {
    let bucket = Bucket::new();
    let key = bucket.uploaded_by_the_previous_release().await;
    assert_eq!(bucket.layout(&key).await, SealedLayout::UnboundStream);

    let planned = migrations::plan(&bucket.backend, &bucket.cipher, Step::Contract)
        .await
        .unwrap();
    assert_eq!(outcome_in(&planned).changed, 1, "{planned:?}");
    assert_eq!(bucket.revision().await, (0, 0));

    let applied = migrations::run_pending(&bucket.backend, &bucket.cipher, Step::Contract)
        .await
        .unwrap();

    assert_eq!(outcome_in(&applied).changed, 1, "{applied:?}");
    assert_eq!(bucket.layout(&key).await, SealedLayout::BoundStream);
    assert_eq!(bucket.download().await, CONTENT);
    assert_eq!(bucket.revision().await, (CURRENT_DATA_VERSION, STREAM_READER_FLOOR));
}

/// Left as it is, and the migration stays pending instead of counting it done.
#[tokio::test]
async fn an_object_the_key_does_not_open_is_not_rewritten() {
    let mut bucket = Bucket::new();
    let key = bucket.uploaded_by_the_previous_release().await;
    let before = sealed_bytes(&bucket, &key).await;
    bucket.cipher = Arc::new(Cipher::from_key(&[2; 32], CipherAlgorithm::XChaCha20Poly1305));

    let applied = migrations::run_pending(&bucket.backend, &bucket.cipher, Step::Contract)
        .await
        .unwrap();

    let (last, outcome) = applied.last().unwrap();
    assert_eq!((last.name, outcome.incomplete), ("stored-formats", 1), "{outcome:?}");
    assert_eq!(bucket.revision().await.0, PREVIOUS_RELEASE_REVISION);
    assert_eq!(sealed_bytes(&bucket, &key).await, before);
}

/// Before the object itself, so that no binary that can't read it opens a
/// bucket that holds it.
#[tokio::test]
async fn the_first_upload_shuts_the_previous_release_out() {
    let bucket = Bucket::new();
    assert_eq!(bucket.revision().await, (0, 0));

    let key = bucket.upload().await;

    assert_eq!(bucket.layout(&key).await, SealedLayout::BoundStream);
    assert_eq!(bucket.revision().await, (0, STREAM_READER_FLOOR));
}

/// More than s3db rewrites in memory.
#[tokio::test]
async fn a_large_object_is_sealed_again_too() {
    let content = vec![7; 65 * 1024 * 1024];
    let bucket = Bucket::new();
    let key = bucket.uploaded_by_the_previous_release().await;
    bucket.replace(&key, seal_unbound(&key, &content)).await;

    let applied = migrations::run_pending(&bucket.backend, &bucket.cipher, Step::Contract)
        .await
        .unwrap();

    let outcome = outcome_in(&applied);
    assert_eq!((outcome.changed, outcome.incomplete), (1, 0), "{outcome:?}");
    assert_eq!(bucket.layout(&key).await, SealedLayout::BoundStream);
    assert!(bucket.download().await == content);
    assert_eq!(bucket.revision().await.0, CURRENT_DATA_VERSION);
}

/// The only copy there is, so it is never replaced by what could be read of it.
#[tokio::test]
async fn a_large_object_that_does_not_open_is_left_and_keeps_the_migration_pending() {
    let bucket = Bucket::new();
    let key = bucket.uploaded_by_the_previous_release().await;
    let mut sealed = sealed_bytes(&bucket, &key).await;
    sealed.resize(65 * 1024 * 1024, 0);
    bucket.replace(&key, sealed.clone()).await;

    let applied = migrations::run_pending(&bucket.backend, &bucket.cipher, Step::Contract)
        .await
        .unwrap();

    assert_eq!(applied.last().unwrap().1.incomplete, 1, "{applied:?}");
    assert_eq!(bucket.revision().await.0, PREVIOUS_RELEASE_REVISION);
    assert!(sealed_bytes(&bucket, &key).await == sealed);
}

/// As a restore leaves it: the objects of an old backup in a bucket that is
/// past the migration.
#[tokio::test]
async fn the_contract_step_takes_what_turns_up_after_the_migration() {
    let bucket = Bucket::new();
    let key = bucket.upload().await;
    migrations::run_pending(&bucket.backend, &bucket.cipher, Step::Contract)
        .await
        .unwrap();
    assert_eq!(bucket.revision().await.0, CURRENT_DATA_VERSION);
    bucket.replace(&key, seal_unbound(&key, CONTENT)).await;

    let rolling = migrations::plan(&bucket.backend, &bucket.cipher, Step::Rolling)
        .await
        .unwrap();
    assert!(rolling.is_empty(), "{rolling:?}");
    let planned = migrations::plan(&bucket.backend, &bucket.cipher, Step::Contract)
        .await
        .unwrap();
    assert_eq!(planned.len(), 1, "{planned:?}");
    assert_eq!(bucket.layout(&key).await, SealedLayout::UnboundStream);

    migrations::run_pending(&bucket.backend, &bucket.cipher, Step::Contract)
        .await
        .unwrap();
    assert_eq!(bucket.layout(&key).await, SealedLayout::BoundStream);
    assert_eq!(bucket.download().await, CONTENT);
    let again = migrations::run_pending(&bucket.backend, &bucket.cipher, Step::Contract)
        .await
        .unwrap();
    assert!(again.is_empty(), "{again:?}");
}

#[tokio::test]
async fn an_object_counts_its_own_size_in_either_format() {
    let bucket = Bucket::new();
    let size = CONTENT.len() as u64;

    bucket.upload().await;
    let ours = lfs_stats(bucket.backend.as_ref(), &bucket.uid).await.unwrap();
    bucket.uploaded_by_the_previous_release().await;
    let theirs = lfs_stats(bucket.backend.as_ref(), &bucket.uid).await.unwrap();

    assert_eq!((ours.bytes, theirs.bytes), (size, size));
    assert!(bucket.remote().lfs_object_exists(OID).await.unwrap());
}

/// s3db has a finding for each collection, all for the same step.
#[tokio::test]
async fn the_dry_run_names_each_step_once() {
    let bucket = Bucket::new();
    bucket.uploaded_by_the_previous_release().await;
    for key in [
        ".conf/users/.deleted/one.json",
        ".conf/users/.deleted/two.json",
        ".conf/groups/.deleted/three.json",
    ] {
        let tombstone = serde_json::json!({ "deleted_at_ms": 1, "purge_state": "Purged", "restore_etag": null });
        let record = rmp_serde::to_vec_named(&tombstone).unwrap();
        let sealed = bucket.cipher.seal(key, &record, CompressionStrategy::None).unwrap();
        let _ = bucket.backend.put_cas(key, sealed, None).await.unwrap();
    }

    let planned = migrations::plan(&bucket.backend, &bucket.cipher, Step::Contract)
        .await
        .unwrap();

    let summary = &outcome_in(&planned).summary;
    assert_eq!(summary.matches("move-tombstones").count(), 1, "{summary}");
}

/// The spool of a server that is still up can hide a write in the older format,
/// and only stopping it tells.
#[test]
fn a_running_server_leaves_it_pending_and_the_log_says_to_stop_it() {
    let logged = gitquarry_test_support::warnings(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let bucket = Bucket::new();
            bucket.uploaded_by_the_previous_release().await;
            let spool = bucket.dir.path().join("spool");
            let server = s3db::SpooledBackend::new(Arc::clone(&bucket.backend), &spool);
            let _ = server.put_cas("avatars/one", b"x".to_vec(), None).await.unwrap();
            let command: Arc<dyn Backend> = Arc::new(s3db::SpooledBackend::new(Arc::clone(&bucket.backend), &spool));

            let applied = migrations::run_pending(&command, &bucket.cipher, Step::Contract)
                .await
                .unwrap();

            assert_eq!(applied.last().unwrap().1.incomplete, 1, "{applied:?}");
            assert_eq!(bucket.revision().await.0, PREVIOUS_RELEASE_REVISION);
        });
    });
    assert!(logged.contains("stop the server and its modules"), "{logged}");
}
