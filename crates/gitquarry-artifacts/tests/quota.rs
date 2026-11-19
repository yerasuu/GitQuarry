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
        max_versions_per_package: 1000,
        max_packument_bytes: 64 << 20,
        max_concurrent_downloads: 16,
        max_concurrent_publishes: 4,
        download_idle_timeout_secs: 60,
    }
}

async fn write(dir: &Path, name: &str, content: &[u8]) -> PathBuf {
    let path = dir.join(name);
    tokio::fs::write(&path, content).await.unwrap();
    path
}

struct Publish<'a> {
    owner: &'a NamespaceOwner,
    name: &'a str,
    version: &'a str,
    sources: &'a [&'a Path],
    /// Bytes of filler in the manifest, as `npm publish` would send a readme.
    padding: usize,
}

async fn publish_with(
    backend: &dyn Backend,
    cipher: &s3db_crypto::Cipher,
    limits: &Limits,
    publish: Publish<'_>,
) -> anyhow::Result<()> {
    let filenames: Vec<String> = (0..publish.sources.len()).map(|i| format!("file-{i}.tgz")).collect();
    let files = publish
        .sources
        .iter()
        .zip(&filenames)
        .map(|(source, filename)| NewPackageFile {
            filename,
            source,
            sha256: None,
        })
        .collect();
    let format_metadata = if publish.padding == 0 {
        serde_json::json!({})
    } else {
        serde_json::json!({ "readme": "r".repeat(publish.padding) })
    };
    package::publish_version(
        backend,
        cipher,
        limits,
        "npm",
        publish.name,
        NewPackageVersion {
            owner: publish.owner,
            version: publish.version,
            files,
            format_metadata,
            uploaded_by: "alice",
        },
    )
    .await?;
    Ok(())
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
    let publish = Publish {
        owner,
        name,
        version,
        sources,
        padding: 0,
    };
    publish_with(backend, cipher, limits, publish).await
}

/// What the bucket holds of `name`'s version records, sealed: what their
/// publishes were charged for them.
async fn record_bytes(backend: &dyn Backend, name: &str) -> u64 {
    backend
        .list_prefix(&format!("artifacts/pkg/npm/{name}/versions/"))
        .await
        .unwrap()
        .iter()
        .map(|(_key, size)| size)
        .sum()
}

async fn used(backend: &dyn Backend, cipher: &s3db_crypto::Cipher, owner: &NamespaceOwner) -> u64 {
    quota::used_bytes(backend, cipher, owner).await.unwrap()
}

#[tokio::test]
async fn a_publish_past_the_quota_is_refused_with_413_and_stores_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let owner = user('1');
    let first = write(dir.path(), "first", b"12345678").await;
    let second = write(dir.path(), "second", b"abcdefgh").await;

    publish(backend.as_ref(), &cipher, &limits(1 << 20), &owner, "1.0.0", &[&first])
        .await
        .unwrap();
    let used_before = used(backend.as_ref(), &cipher, &owner).await;
    assert_eq!(used_before, 8 + record_bytes(backend.as_ref(), "pkg").await);
    // Room for the second blob, not for its record too.
    let limits = limits(used_before + 8);
    let err = publish(backend.as_ref(), &cipher, &limits, &owner, "2.0.0", &[&second])
        .await
        .unwrap_err();

    let refused = err.downcast_ref::<Refused>().unwrap();
    let Refused::QuotaExceeded {
        used_bytes,
        needed_bytes,
        quota_bytes,
    } = refused
    else {
        panic!("{refused:?}");
    };
    assert_eq!((*used_bytes, *quota_bytes), (used_before, used_before + 8));
    assert!(*needed_bytes > 8, "{needed_bytes}");
    assert_eq!(refused.status(), axum::http::StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(used(backend.as_ref(), &cipher, &owner).await, used_before);
    assert!(
        package::fetch_version(backend.as_ref(), &cipher, "npm", "pkg", "2.0.0")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(backend.list_prefix("artifacts/blobs/").await.unwrap().len(), 1);
}

#[tokio::test]
async fn republishing_identical_bytes_charges_only_the_new_record() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let owner = user('2');
    let limits = limits(1 << 20);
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

    assert_eq!(
        used(backend.as_ref(), &cipher, &owner).await,
        8 + record_bytes(backend.as_ref(), "pkg").await
    );
}

#[tokio::test]
async fn a_new_version_of_paid_bytes_is_refused_at_the_quota_for_its_record() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let owner = user('6');
    let tarball = write(dir.path(), "tarball", b"12345678").await;
    publish(
        backend.as_ref(),
        &cipher,
        &limits(1 << 20),
        &owner,
        "1.0.0",
        &[&tarball],
    )
    .await
    .unwrap();
    let full = limits(used(backend.as_ref(), &cipher, &owner).await);

    let err = publish(backend.as_ref(), &cipher, &full, &owner, "1.0.1", &[&tarball])
        .await
        .unwrap_err();

    assert!(matches!(
        err.downcast_ref::<Refused>(),
        Some(Refused::QuotaExceeded { .. })
    ));
    assert_eq!(used(backend.as_ref(), &cipher, &owner).await, full.quota_bytes);
}

#[tokio::test]
async fn deleting_a_package_keeps_its_bytes_charged_and_a_republish_pays_only_its_record() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let owner = user('3');
    let limits = limits(1 << 20);
    let tarball = write(dir.path(), "tarball", b"12345678").await;

    publish(backend.as_ref(), &cipher, &limits, &owner, "1.0.0", &[&tarball])
        .await
        .unwrap();
    let first_record = record_bytes(backend.as_ref(), "pkg").await;
    package::delete_package(backend.as_ref(), "npm", "pkg").await.unwrap();
    assert_eq!(used(backend.as_ref(), &cipher, &owner).await, 8 + first_record);

    publish(backend.as_ref(), &cipher, &limits, &owner, "1.0.0", &[&tarball])
        .await
        .unwrap();
    assert_eq!(
        used(backend.as_ref(), &cipher, &owner).await,
        8 + first_record + record_bytes(backend.as_ref(), "pkg").await
    );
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

    assert_eq!(
        used(backend.as_ref(), &cipher, &alice).await,
        12 + record_bytes(backend.as_ref(), "pkg").await
    );
    assert_eq!(
        used(backend.as_ref(), &cipher, &bob).await,
        12 + record_bytes(backend.as_ref(), "other-pkg").await
    );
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

    assert_eq!(
        used(backend.as_ref(), &cipher, &owner).await,
        10 + record_bytes(backend.as_ref(), "pkg").await
    );
}

/// The live reproduction of #227: one 20-byte tarball under a new version
/// each time, with a 250 kB manifest. Each version is charged its record, so
/// the quota stops them; uncharged, all 40 went through.
#[tokio::test]
async fn forty_versions_of_one_tarball_with_large_manifests_stop_at_the_quota() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let owner = user('7');
    let limits = limits(3 << 20);
    let tarball = write(dir.path(), "tarball", &[7u8; 20]).await;

    let mut published = 0;
    for n in 0..40 {
        let version = format!("4.0.{n}");
        let publish = Publish {
            owner: &owner,
            name: "gq207-hello",
            version: &version,
            sources: &[&tarball],
            padding: 250_000,
        };
        match publish_with(backend.as_ref(), &cipher, &limits, publish).await {
            Ok(()) => published += 1,
            Err(err) => assert!(
                matches!(err.downcast_ref::<Refused>(), Some(Refused::QuotaExceeded { .. })),
                "{err:#}"
            ),
        }
    }

    let records = record_bytes(backend.as_ref(), "gq207-hello").await;
    let used = used(backend.as_ref(), &cipher, &owner).await;
    assert_eq!(used, 20 + records);
    assert!(used <= limits.quota_bytes);
    assert_eq!(published, 12);
    assert!(limits.quota_bytes - used < records / published + 64);
    let stored = backend
        .list_prefix("artifacts/pkg/npm/gq207-hello/versions/")
        .await
        .unwrap()
        .len();
    assert_eq!(stored as u64, published);
}

#[tokio::test]
async fn concurrent_publishes_never_take_the_owner_past_the_quota() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let owner = Arc::new(user('8'));
    let tarball = write(dir.path(), "tarball", b"same bytes").await;
    // Room for three racers' reservations (the blob, until one of them
    // charges it, and a record of a little over 50 kB each), not for four.
    let limits = limits(3 * 50_400);
    const RACERS: usize = 8;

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
            let publish = Publish {
                owner: &owner,
                name: "pkg",
                version: &version,
                sources: &[&tarball],
                padding: 50_000,
            };
            publish_with(backend.as_ref(), &cipher, &limits, publish).await
        }));
    }
    let mut published = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(()) => published += 1,
            Err(err) => assert!(
                matches!(err.downcast_ref::<Refused>(), Some(Refused::QuotaExceeded { .. })),
                "{err:#}"
            ),
        }
    }

    let used = used(backend.as_ref(), &cipher, &owner).await;
    assert_eq!(published, 3);
    assert_eq!(used, 10 + record_bytes(backend.as_ref(), "pkg").await);
    assert!(used <= limits.quota_bytes);
}

#[tokio::test]
async fn the_losers_of_a_version_race_get_their_record_bytes_back() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let owner = Arc::new(user('9'));
    const RACERS: usize = 4;

    let mut tasks = Vec::with_capacity(RACERS);
    for racer in 0..RACERS {
        let source = write(
            dir.path(),
            &format!("racer-{racer}"),
            format!("racer {racer}").as_bytes(),
        )
        .await;
        let (backend, cipher, owner) = (Arc::clone(&backend), Arc::clone(&cipher), Arc::clone(&owner));
        tasks.push(tokio::spawn(async move {
            let publish = Publish {
                owner: &owner,
                name: "pkg",
                version: "1.0.0",
                sources: &[&source],
                padding: 10_000,
            };
            publish_with(backend.as_ref(), &cipher, &limits(1 << 20), publish).await
        }));
    }
    for task in tasks {
        if let Err(err) = task.await.unwrap() {
            assert_eq!(err.downcast_ref::<Refused>(), Some(&Refused::VersionExists));
        }
    }
    // A loser refused before its upload stored and charged nothing; one that
    // lost the create-only write keeps its 7-byte blob's charge.
    let charges = backend.list_prefix("artifacts/quota/charges/").await.unwrap().len() as u64;
    let blobs_charged = 7 * charges;

    assert_eq!(
        used(backend.as_ref(), &cipher, &owner).await,
        blobs_charged + record_bytes(backend.as_ref(), "pkg").await
    );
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
