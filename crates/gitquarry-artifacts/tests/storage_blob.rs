use gitquarry_artifacts::storage::blob;
use s3db::{Backend, LocalBackend, LocalEngine, LocalParams};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;

fn test_backend_and_cipher(root: &Path) -> (Arc<dyn Backend>, s3db_crypto::Cipher) {
    let backend: Arc<dyn Backend> = Arc::new(LocalBackend::new(&LocalParams {
        bucket: root.to_string_lossy().to_string(),
        engine: LocalEngine::Redb,
    }));
    let cipher = s3db_crypto::Cipher::derive("test passphrase", &[71u8; s3db_crypto::SALT_LEN]).unwrap();
    (backend, cipher)
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn key_of(sha: &str) -> String {
    format!("artifacts/blobs/{sha}")
}

/// Seals `content` under `key` with the bucket's own cipher and stores it
/// raw, as someone with write access to the bucket could.
async fn plant_sealed(backend: &dyn Backend, cipher: &s3db_crypto::Cipher, dir: &Path, key: &str, content: &[u8]) {
    let plain = dir.join("plant.plain");
    let sealed = dir.join("plant.sealed");
    tokio::fs::write(&plain, content).await.unwrap();
    cipher.seal_stream(key, &plain, &sealed).await.unwrap();
    backend.put_stream(key, &sealed).await.unwrap();
}

#[tokio::test]
async fn upload_then_download_roundtrips_the_same_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());

    let source = dir.path().join("source.bin");
    tokio::fs::write(&source, b"hello world").await.unwrap();

    let (digest, len) = blob::upload_blob(backend.as_ref(), &cipher, &source, None)
        .await
        .unwrap();
    assert_eq!(len, 11);
    assert!(blob::blob_exists(backend.as_ref(), &digest).await.unwrap());

    let dest = dir.path().join("dest.bin");
    blob::download_blob(backend.as_ref(), &cipher, &digest, &dest)
        .await
        .unwrap();
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"hello world");
}

#[tokio::test]
async fn upload_with_the_matching_declared_sha256_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let source = dir.path().join("source.bin");
    tokio::fs::write(&source, b"declared").await.unwrap();
    let sha = sha256_hex(b"declared");

    let (digest, _) = blob::upload_blob(backend.as_ref(), &cipher, &source, Some(&sha))
        .await
        .unwrap();
    assert_eq!(digest, sha);
    assert!(blob::blob_exists(backend.as_ref(), &sha).await.unwrap());
}

#[tokio::test]
async fn upload_with_a_wrong_declared_sha256_is_rejected_and_stores_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let source = dir.path().join("source.bin");
    tokio::fs::write(&source, b"actual bytes").await.unwrap();

    let wrong = sha256_hex(b"other bytes");
    assert!(
        blob::upload_blob(backend.as_ref(), &cipher, &source, Some(&wrong))
            .await
            .is_err()
    );
    assert!(
        blob::upload_blob(backend.as_ref(), &cipher, &source, Some("abc"))
            .await
            .is_err()
    );
    assert!(backend.list_prefix("artifacts/blobs/").await.unwrap().is_empty());
}

#[tokio::test]
async fn uploading_identical_content_twice_stores_one_object() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());

    let source = dir.path().join("source.bin");
    tokio::fs::write(&source, b"same content").await.unwrap();

    let (digest1, _) = blob::upload_blob(backend.as_ref(), &cipher, &source, None)
        .await
        .unwrap();
    let (digest2, _) = blob::upload_blob(backend.as_ref(), &cipher, &source, None)
        .await
        .unwrap();
    assert_eq!(digest1, digest2);
    let stored = backend.list_prefix("artifacts/blobs/").await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].0, key_of(&digest1));
}

#[tokio::test]
async fn blob_exists_is_false_for_a_never_uploaded_digest() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, _cipher) = test_backend_and_cipher(dir.path());
    assert!(!blob::blob_exists(backend.as_ref(), &"a".repeat(64)).await.unwrap());
}

#[tokio::test]
async fn a_longer_key_sharing_the_prefix_neither_exists_nor_dedups() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let content = b"real content";
    let sha = sha256_hex(content);
    let partial = format!("{}.part", key_of(&sha));
    plant_sealed(backend.as_ref(), &cipher, dir.path(), &partial, b"real").await;

    assert!(!blob::blob_exists(backend.as_ref(), &sha).await.unwrap());

    let source = dir.path().join("source.bin");
    tokio::fs::write(&source, content).await.unwrap();
    blob::upload_blob(backend.as_ref(), &cipher, &source, None)
        .await
        .unwrap();
    assert!(blob::blob_exists(backend.as_ref(), &sha).await.unwrap());

    let dest = dir.path().join("dest.bin");
    blob::download_blob(backend.as_ref(), &cipher, &sha, &dest)
        .await
        .unwrap();
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), content);
}

#[tokio::test]
async fn download_rejects_content_that_does_not_hash_to_its_key() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let sha = sha256_hex(b"what the key promises");
    plant_sealed(backend.as_ref(), &cipher, dir.path(), &key_of(&sha), b"something else").await;

    let dest = dir.path().join("dest.bin");
    tokio::fs::write(&dest, b"previous").await.unwrap();
    let err = blob::download_blob(backend.as_ref(), &cipher, &sha, &dest)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("integrity"), "{err:#}");
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"previous");
}

#[tokio::test]
async fn download_rejects_a_blob_moved_from_another_key() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let source = dir.path().join("source.bin");
    tokio::fs::write(&source, b"original").await.unwrap();
    let (digest, _) = blob::upload_blob(backend.as_ref(), &cipher, &source, None)
        .await
        .unwrap();

    let raw = dir.path().join("raw.sealed");
    backend.get_stream(&key_of(&digest), &raw).await.unwrap();
    let other = sha256_hex(b"other");
    backend.put_stream(&key_of(&other), &raw).await.unwrap();

    let dest = dir.path().join("dest.bin");
    let err = blob::download_blob(backend.as_ref(), &cipher, &other, &dest)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("decrypt"), "{err:#}");
    assert!(!dest.exists());
}

#[tokio::test]
async fn download_rejects_a_corrupted_blob() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let source = dir.path().join("source.bin");
    tokio::fs::write(&source, b"will be corrupted").await.unwrap();
    let (digest, _) = blob::upload_blob(backend.as_ref(), &cipher, &source, None)
        .await
        .unwrap();

    let raw = dir.path().join("raw.sealed");
    backend.get_stream(&key_of(&digest), &raw).await.unwrap();
    let mut bytes = tokio::fs::read(&raw).await.unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x01;
    tokio::fs::write(&raw, &bytes).await.unwrap();
    backend.put_stream(&key_of(&digest), &raw).await.unwrap();

    let dest = dir.path().join("dest.bin");
    assert!(
        blob::download_blob(backend.as_ref(), &cipher, &digest, &dest)
            .await
            .is_err()
    );
    assert!(!dest.exists());
}

#[tokio::test]
async fn upload_refuses_to_reuse_a_stored_blob_that_does_not_verify() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let content = b"genuine upload";
    let sha = sha256_hex(content);
    plant_sealed(backend.as_ref(), &cipher, dir.path(), &key_of(&sha), b"planted").await;

    let source = dir.path().join("source.bin");
    tokio::fs::write(&source, content).await.unwrap();
    assert!(
        blob::upload_blob(backend.as_ref(), &cipher, &source, None)
            .await
            .is_err()
    );
}
