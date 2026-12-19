use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use axum::routing::post;
use gitquarry_artifacts::config::Limits;
use gitquarry_artifacts::error::Refused;
use gitquarry_artifacts::storage::blob;
use s3db::{Backend, LocalBackend, LocalEngine, LocalParams};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use tower::ServiceExt;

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

const MAX_BYTES: u64 = 1 << 20;

async fn upload(
    backend: &dyn Backend,
    cipher: &s3db_crypto::Cipher,
    source: &Path,
    declared_sha256: Option<&str>,
) -> anyhow::Result<(String, u64)> {
    let hashed = blob::hash_source(source, declared_sha256, MAX_BYTES).await?;
    blob::upload_blob(backend, cipher, &hashed).await?;
    Ok((hashed.sha256().to_string(), hashed.size()))
}

fn refusal(err: &anyhow::Error) -> Option<&Refused> {
    err.downcast_ref::<Refused>()
}

#[tokio::test]
async fn a_file_over_the_limit_is_refused_with_413() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("big.bin");
    tokio::fs::write(&source, b"12345").await.unwrap();

    let err = blob::hash_source(&source, None, 4).await.unwrap_err();
    assert_eq!(refusal(&err), Some(&Refused::BlobTooLarge { max_bytes: 4 }));
    assert_eq!(refusal(&err).unwrap().status(), StatusCode::PAYLOAD_TOO_LARGE);

    let exact = blob::hash_source(&source, None, 5).await.unwrap();
    assert_eq!(exact.size(), 5);
}

#[tokio::test]
async fn spool_stops_writing_at_the_limit() {
    let body: &[u8] = b"0123456789";
    let err = blob::spool(body, 4).await.unwrap_err();
    assert_eq!(refusal(&err), Some(&Refused::BlobTooLarge { max_bytes: 4 }));

    let spooled = blob::spool(body, 10).await.unwrap();
    assert_eq!(tokio::fs::read(spooled.path()).await.unwrap(), body);
}

#[tokio::test]
async fn a_body_over_the_route_limit_is_answered_with_413() {
    let limits = Limits {
        max_blob_bytes: 4,
        quota_bytes: 1 << 20,
        max_versions_per_package: 1000,
        max_packument_bytes: 64 << 20,
        max_concurrent_downloads: 16,
        max_concurrent_publishes: 4,
        download_idle_timeout_secs: 60,
    };
    let app = Router::new()
        .route("/upload", post(|body: Bytes| async move { body.len().to_string() }))
        .layer(limits.body_limit());
    let send = |body: &'static [u8]| {
        app.clone()
            .oneshot(Request::post("/upload").body(Body::from(body)).unwrap())
    };

    assert_eq!(send(b"1234").await.unwrap().status(), StatusCode::OK);
    assert_eq!(send(b"12345").await.unwrap().status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn upload_then_download_roundtrips_the_same_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());

    let source = dir.path().join("source.bin");
    tokio::fs::write(&source, b"hello world").await.unwrap();

    let (digest, len) = upload(backend.as_ref(), &cipher, &source, None).await.unwrap();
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

    let (digest, _) = upload(backend.as_ref(), &cipher, &source, Some(&sha)).await.unwrap();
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
    let err = upload(backend.as_ref(), &cipher, &source, Some(&wrong))
        .await
        .unwrap_err();
    assert_eq!(err.downcast_ref::<Refused>(), Some(&Refused::DigestMismatch));
    assert!(upload(backend.as_ref(), &cipher, &source, Some("abc")).await.is_err());
    assert!(backend.list_prefix("artifacts/blobs/").await.unwrap().is_empty());
}

#[tokio::test]
async fn uploading_identical_content_twice_stores_one_object() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());

    let source = dir.path().join("source.bin");
    tokio::fs::write(&source, b"same content").await.unwrap();

    let (digest1, _) = upload(backend.as_ref(), &cipher, &source, None).await.unwrap();
    let (digest2, _) = upload(backend.as_ref(), &cipher, &source, None).await.unwrap();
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
    upload(backend.as_ref(), &cipher, &source, None).await.unwrap();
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
    let (digest, _) = upload(backend.as_ref(), &cipher, &source, None).await.unwrap();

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
    let (digest, _) = upload(backend.as_ref(), &cipher, &source, None).await.unwrap();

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
    assert!(upload(backend.as_ref(), &cipher, &source, None).await.is_err());
}
