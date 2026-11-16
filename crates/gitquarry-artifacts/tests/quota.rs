use gitquarry_artifacts::config::Limits;
use gitquarry_artifacts::domain::package::{self, NewPackageFile, NewPackageVersion};
use gitquarry_artifacts::error::Refused;
use gitquarry_artifacts::storage::quota;
use gitquarry_wire::Uid;
use gitquarry_wire::artifacts::NamespaceOwner;
use s3db::{Backend, LocalBackend, LocalEngine, LocalParams};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn test_backend_and_cipher(root: &Path) -> (Arc<dyn Backend>, Arc<s3db_crypto::Cipher>) {
    let backend: Arc<dyn Backend> = Arc::new(LocalBackend::new(&LocalParams {
        bucket: root.to_string_lossy().to_string(),
        engine: LocalEngine::Redb,
    }));
    let cipher = s3db_crypto::Cipher::derive("test passphrase", &[23u8; s3db_crypto::SALT_LEN]).unwrap();
    (backend, Arc::new(cipher))
}

fn user(hex_digit: char) -> NamespaceOwner {
    NamespaceOwner::User(Uid::from(hex_digit.to_string().repeat(32)))
}

fn limits(quota_bytes: u64) -> Limits {
    Limits {
        max_blob_bytes: 1 << 20,
        quota_bytes,
    }
}

async fn write(dir: &Path, name: &str, content: &[u8]) -> PathBuf {
    let path = dir.join(name);
    tokio::fs::write(&path, content).await.unwrap();
    path
}

async fn publish(
    backend: &dyn Backend,
    cipher: &s3db_crypto::Cipher,
    limits: &Limits,
    owner: &NamespaceOwner,
    version: &str,
    sources: &[&Path],
) -> anyhow::Result<()> {
    publish_package(backend, cipher, limits, owner, "pkg", version, sources).await
}

async fn publish_package(
    backend: &dyn Backend,
    cipher: &s3db_crypto::Cipher,
    limits: &Limits,
    owner: &NamespaceOwner,
    name: &str,
    version: &str,
    sources: &[&Path],
) -> anyhow::Result<()> {
    let filenames: Vec<String> = (0..sources.len()).map(|i| format!("file-{i}.tgz")).collect();
    let files = sources
        .iter()
        .zip(&filenames)
        .map(|(source, filename)| NewPackageFile {
            filename,
            source,
            sha256: None,
        })
        .collect();
    package::publish_version(
        backend,
        cipher,
        limits,
        "npm",
        name,
        NewPackageVersion {
            owner,
            version,
            files,
            format_metadata: serde_json::json!({}),
            uploaded_by: "alice",
        },
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn a_publish_past_the_quota_is_refused_with_413_and_stores_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let owner = user('1');
    let limits = limits(10);
    let first = write(dir.path(), "first", b"12345678").await;
    let second = write(dir.path(), "second", b"abcdefgh").await;

    publish(backend.as_ref(), &cipher, &limits, &owner, "1.0.0", &[&first])
        .await
        .unwrap();
    let err = publish(backend.as_ref(), &cipher, &limits, &owner, "2.0.0", &[&second])
        .await
        .unwrap_err();

    let refused = err.downcast_ref::<Refused>().unwrap();
    assert_eq!(
        refused,
        &Refused::QuotaExceeded {
            used_bytes: 8,
            needed_bytes: 8,
            quota_bytes: 10
        }
    );
    assert_eq!(refused.status(), axum::http::StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(quota::used_bytes(backend.as_ref(), &cipher, &owner).await.unwrap(), 8);
    assert!(
        package::fetch_version(backend.as_ref(), &cipher, "npm", "pkg", "2.0.0")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(backend.list_prefix("artifacts/blobs/").await.unwrap().len(), 1);
}

#[tokio::test]
async fn republishing_identical_bytes_is_free_even_at_the_quota() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let owner = user('2');
    let limits = limits(8);
    let tarball = write(dir.path(), "tarball", b"12345678").await;

    publish(backend.as_ref(), &cipher, &limits, &owner, "1.0.0", &[&tarball])
        .await
        .unwrap();
    publish(
        backend.as_ref(),
        &cipher,
        &limits,
        &owner,
        "1.0.1",
        &[&tarball, &tarball],
    )
    .await
    .unwrap();

    assert_eq!(quota::used_bytes(backend.as_ref(), &cipher, &owner).await.unwrap(), 8);
}

#[tokio::test]
async fn deleting_a_package_keeps_its_bytes_charged_and_a_republish_free() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let owner = user('3');
    let limits = limits(8);
    let tarball = write(dir.path(), "tarball", b"12345678").await;

    publish(backend.as_ref(), &cipher, &limits, &owner, "1.0.0", &[&tarball])
        .await
        .unwrap();
    package::delete_package(backend.as_ref(), "npm", "pkg").await.unwrap();
    assert_eq!(quota::used_bytes(backend.as_ref(), &cipher, &owner).await.unwrap(), 8);

    publish(backend.as_ref(), &cipher, &limits, &owner, "1.0.0", &[&tarball])
        .await
        .unwrap();
    assert_eq!(quota::used_bytes(backend.as_ref(), &cipher, &owner).await.unwrap(), 8);
}

#[tokio::test]
async fn each_owner_pays_for_a_blob_another_owner_already_stored() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let (alice, bob) = (user('4'), NamespaceOwner::Group(Uid::from("4".repeat(32))));
    let limits = limits(1 << 20);
    let tarball = write(dir.path(), "tarball", b"shared bytes").await;

    publish(backend.as_ref(), &cipher, &limits, &alice, "1.0.0", &[&tarball])
        .await
        .unwrap();
    publish_package(
        backend.as_ref(),
        &cipher,
        &limits,
        &bob,
        "other-pkg",
        "2.0.0",
        &[&tarball],
    )
    .await
    .unwrap();

    assert_eq!(quota::used_bytes(backend.as_ref(), &cipher, &alice).await.unwrap(), 12);
    assert_eq!(quota::used_bytes(backend.as_ref(), &cipher, &bob).await.unwrap(), 12);
}

#[tokio::test]
async fn concurrent_publishes_of_the_same_bytes_charge_them_once() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let owner = Arc::new(user('5'));
    let tarball = write(dir.path(), "tarball", b"same bytes").await;
    const RACERS: usize = 4;

    let mut tasks = Vec::with_capacity(RACERS);
    for racer in 0..RACERS {
        let (backend, cipher, owner, tarball) = (
            Arc::clone(&backend),
            Arc::clone(&cipher),
            Arc::clone(&owner),
            tarball.clone(),
        );
        tasks.push(tokio::spawn(async move {
            let version = format!("1.0.{racer}");
            publish(
                backend.as_ref(),
                &cipher,
                &limits(1 << 20),
                &owner,
                &version,
                &[&tarball],
            )
            .await
        }));
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }

    assert_eq!(quota::used_bytes(backend.as_ref(), &cipher, &owner).await.unwrap(), 10);
}

#[tokio::test]
async fn an_owner_uid_that_would_escape_its_key_is_refused_before_any_write() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let owner = NamespaceOwner::User(Uid::from(format!("../{}", "a".repeat(29))));
    let tarball = write(dir.path(), "tarball", b"bytes").await;

    assert!(
        publish(
            backend.as_ref(),
            &cipher,
            &limits(1 << 20),
            &owner,
            "1.0.0",
            &[&tarball]
        )
        .await
        .is_err()
    );
    assert!(quota::used_bytes(backend.as_ref(), &cipher, &owner).await.is_err());
    assert!(backend.list_prefix("artifacts/").await.unwrap().is_empty());
}
