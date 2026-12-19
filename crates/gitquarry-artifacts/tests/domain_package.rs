use gitquarry_artifacts::config::Limits;
use gitquarry_artifacts::domain::package::{self, NewPackageFile, NewPackageVersion};
use gitquarry_artifacts::error::Refused;
use gitquarry_artifacts::storage::package as storage_package;
use gitquarry_artifacts::storage::{blob, quota};
use gitquarry_wire::Uid;
use gitquarry_wire::artifacts::NamespaceOwner;
use s3db::{LocalBackend, LocalEngine, LocalParams};
use std::sync::{Arc, LazyLock};

static OWNER: LazyLock<NamespaceOwner> = LazyLock::new(|| NamespaceOwner::User(Uid::from("a".repeat(32))));

const LIMITS: Limits = Limits {
    max_blob_bytes: 1 << 20,
    quota_bytes: 1 << 20,
    max_versions_per_package: 1000,
    max_packument_bytes: 64 << 20,
    max_concurrent_downloads: 16,
    max_concurrent_publishes: 4,
    download_idle_timeout_secs: 60,
};

fn test_backend_and_cipher(root: &std::path::Path) -> (Arc<dyn s3db::Backend>, s3db_crypto::Cipher) {
    let backend: Arc<dyn s3db::Backend> = Arc::new(LocalBackend::new(&LocalParams {
        bucket: root.to_string_lossy().to_string(),
        engine: LocalEngine::Redb,
    }));
    let cipher = s3db_crypto::Cipher::derive("test passphrase", &[97u8; s3db_crypto::SALT_LEN]).unwrap();
    (backend, cipher)
}

#[tokio::test]
async fn publish_version_stores_files_as_content_addressed_blobs() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let tarball = dir.path().join("left-pad-1.0.0.tgz");
    tokio::fs::write(&tarball, b"tarball bytes").await.unwrap();

    let published = package::publish_version(
        backend.as_ref(),
        &cipher,
        &LIMITS,
        "npm",
        "left-pad",
        NewPackageVersion {
            owner: &OWNER,
            version: "1.0.0",
            files: vec![NewPackageFile {
                filename: "left-pad-1.0.0.tgz",
                source: &tarball,
                sha256: None,
            }],
            format_metadata: serde_json::json!({"name": "left-pad"}),
            uploaded_by: "alice",
        },
    )
    .await
    .unwrap();

    assert_eq!(published.files.len(), 1);
    assert_eq!(published.files[0].size, 13);

    // The package itself gets created implicitly on first publish.
    let (meta, _etag) = storage_package::get_package(backend.as_ref(), &cipher, "npm", "left-pad")
        .await
        .unwrap();
    assert_eq!(meta.unwrap().name, "left-pad");
}

#[tokio::test]
async fn publish_version_rejects_republishing_the_same_version() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let tarball = dir.path().join("pkg.tgz");
    tokio::fs::write(&tarball, b"v1").await.unwrap();

    fn new(tarball: &std::path::Path) -> NewPackageVersion<'_> {
        NewPackageVersion {
            owner: &OWNER,
            version: "1.0.0",
            files: vec![NewPackageFile {
                filename: "pkg.tgz",
                source: tarball,
                sha256: None,
            }],
            format_metadata: serde_json::json!({}),
            uploaded_by: "alice",
        }
    }
    package::publish_version(backend.as_ref(), &cipher, &LIMITS, "npm", "pkg", new(&tarball))
        .await
        .unwrap();

    let err = package::publish_version(backend.as_ref(), &cipher, &LIMITS, "npm", "pkg", new(&tarball))
        .await
        .unwrap_err();
    let refused = err.downcast_ref::<Refused>().unwrap();
    assert_eq!(refused, &Refused::VersionExists);
    assert_eq!(refused.status(), axum::http::StatusCode::CONFLICT);
}

#[tokio::test]
async fn of_concurrent_publishes_of_one_version_exactly_one_wins() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let cipher = Arc::new(cipher);
    const RACERS: usize = 4;

    let mut tasks = Vec::with_capacity(RACERS);
    for racer in 0..RACERS {
        let source = dir.path().join(format!("racer-{racer}.tgz"));
        tokio::fs::write(&source, format!("content of racer {racer}"))
            .await
            .unwrap();
        let (backend, cipher) = (Arc::clone(&backend), Arc::clone(&cipher));
        tasks.push(tokio::spawn(async move {
            let published = package::publish_version(
                backend.as_ref(),
                &cipher,
                &LIMITS,
                "npm",
                "pkg",
                NewPackageVersion {
                    owner: &OWNER,
                    version: "1.0.0",
                    files: vec![NewPackageFile {
                        filename: "pkg.tgz",
                        source: &source,
                        sha256: None,
                    }],
                    format_metadata: serde_json::json!({}),
                    uploaded_by: "alice",
                },
            )
            .await;
            published.map_err(|err| err.downcast::<Refused>().unwrap())
        }));
    }
    let mut winners = Vec::new();
    for task in tasks {
        match task.await.unwrap() {
            Ok(published) => winners.push(published),
            Err(refused) => assert_eq!(refused, Refused::VersionExists),
        }
    }

    assert_eq!(winners.len(), 1);
    let stored = package::fetch_version(backend.as_ref(), &cipher, "npm", "pkg", "1.0.0")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.files[0].sha256, winners[0].files[0].sha256);
}

#[tokio::test]
async fn fetch_version_returns_none_for_a_nonexistent_version() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    assert!(
        package::fetch_version(backend.as_ref(), &cipher, "npm", "pkg", "9.9.9")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn delete_package_keeps_a_blob_another_package_still_references() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let tarball = dir.path().join("shared.tgz");
    tokio::fs::write(&tarball, b"same bytes").await.unwrap();
    let new = |tarball| NewPackageVersion {
        owner: &OWNER,
        version: "1.0.0",
        files: vec![NewPackageFile {
            filename: "shared.tgz",
            source: tarball,
            sha256: None,
        }],
        format_metadata: serde_json::json!({}),
        uploaded_by: "alice",
    };
    let kept = package::publish_version(backend.as_ref(), &cipher, &LIMITS, "npm", "kept", new(&tarball))
        .await
        .unwrap();
    package::publish_version(backend.as_ref(), &cipher, &LIMITS, "npm", "gone", new(&tarball))
        .await
        .unwrap();

    package::delete_package(backend.as_ref(), "npm", "gone").await.unwrap();

    assert!(
        package::fetch_version(backend.as_ref(), &cipher, "npm", "gone", "1.0.0")
            .await
            .unwrap()
            .is_none()
    );
    let sha256 = &kept.files[0].sha256;
    let downloaded = dir.path().join("downloaded");
    blob::download_blob(backend.as_ref(), &cipher, sha256, &downloaded)
        .await
        .unwrap();
    assert_eq!(tokio::fs::read(&downloaded).await.unwrap(), b"same bytes");
}

#[tokio::test]
async fn publishing_into_an_existing_package_keeps_its_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let existing = storage_package::PackageMeta {
        name: "pkg".to_string(),
        created_at: "1".to_string(),
        owner: Some(OWNER.clone()),
        version_count: None,
    };
    storage_package::put_package(backend.as_ref(), &cipher, "npm", "pkg", &existing, None)
        .await
        .unwrap();
    let tarball = dir.path().join("pkg.tgz");
    tokio::fs::write(&tarball, b"v2").await.unwrap();

    package::publish_version(
        backend.as_ref(),
        &cipher,
        &LIMITS,
        "npm",
        "pkg",
        NewPackageVersion {
            owner: &OWNER,
            version: "2.0.0",
            files: vec![NewPackageFile {
                filename: "pkg.tgz",
                source: &tarball,
                sha256: None,
            }],
            format_metadata: serde_json::json!({}),
            uploaded_by: "alice",
        },
    )
    .await
    .unwrap();

    let (meta, _etag) = storage_package::get_package(backend.as_ref(), &cipher, "npm", "pkg")
        .await
        .unwrap();
    assert_eq!(meta.unwrap().created_at, "1");
}

#[tokio::test]
async fn publishing_into_another_namespaces_package_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let tarball = dir.path().join("pkg.tgz");
    tokio::fs::write(&tarball, b"v1").await.unwrap();
    let other = NamespaceOwner::Group(Uid::from("b".repeat(32)));
    let publish = |owner, version| {
        package::publish_version(
            backend.as_ref(),
            &cipher,
            &LIMITS,
            "npm",
            "pkg",
            NewPackageVersion {
                owner,
                version,
                files: vec![NewPackageFile {
                    filename: "pkg.tgz",
                    source: &tarball,
                    sha256: None,
                }],
                format_metadata: serde_json::json!({}),
                uploaded_by: "alice",
            },
        )
    };
    publish(&OWNER, "1.0.0").await.unwrap();

    let err = publish(&other, "2.0.0").await.unwrap_err();
    assert_eq!(err.downcast_ref::<Refused>(), Some(&Refused::PackageOwnedElsewhere));
    let (stored, _) = storage_package::get_package_version(backend.as_ref(), &cipher, "npm", "pkg", "2.0.0")
        .await
        .unwrap();
    assert!(stored.is_none());
}

#[tokio::test]
async fn a_file_over_max_blob_bytes_is_refused_and_nothing_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let small = dir.path().join("small.tgz");
    let big = dir.path().join("big.tgz");
    tokio::fs::write(&small, b"ok").await.unwrap();
    tokio::fs::write(&big, b"too large").await.unwrap();
    let limits = Limits {
        max_blob_bytes: 4,
        quota_bytes: 1 << 20,
        max_versions_per_package: 1000,
        max_packument_bytes: 64 << 20,
        max_concurrent_downloads: 16,
        max_concurrent_publishes: 4,
        download_idle_timeout_secs: 60,
    };

    let err = package::publish_version(
        backend.as_ref(),
        &cipher,
        &limits,
        "npm",
        "pkg",
        NewPackageVersion {
            owner: &OWNER,
            version: "1.0.0",
            files: vec![
                NewPackageFile {
                    filename: "small.tgz",
                    source: &small,
                    sha256: None,
                },
                NewPackageFile {
                    filename: "big.tgz",
                    source: &big,
                    sha256: None,
                },
            ],
            format_metadata: serde_json::json!({}),
            uploaded_by: "alice",
        },
    )
    .await
    .unwrap_err();

    let refused = err.downcast_ref::<Refused>().unwrap();
    assert_eq!(refused, &Refused::BlobTooLarge { max_bytes: 4 });
    assert_eq!(refused.status(), axum::http::StatusCode::PAYLOAD_TOO_LARGE);
    assert!(backend.list_prefix("artifacts/").await.unwrap().is_empty());
}

/// Publishes `name` 1.0.0, one 4-byte file of `content`, with a manifest
/// holding `padding` bytes. Names and contents of one length keep every
/// other field of the record the same size, so only `padding` moves it.
async fn publish_padded(
    backend: &dyn s3db::Backend,
    cipher: &s3db_crypto::Cipher,
    dir: &std::path::Path,
    name: &str,
    content: &[u8; 4],
    padding: usize,
) -> anyhow::Result<storage_package::PackageVersionMeta> {
    let source = dir.join(name);
    tokio::fs::write(&source, content).await.unwrap();
    package::publish_version(
        backend,
        cipher,
        &LIMITS,
        "npm",
        name,
        NewPackageVersion {
            owner: &OWNER,
            version: "1.0.0",
            files: vec![NewPackageFile {
                filename: "pkg.tgz",
                source: &source,
                sha256: None,
            }],
            format_metadata: serde_json::json!({ "readme": "r".repeat(padding) }),
            uploaded_by: "alice",
        },
    )
    .await
}

async fn stored_size(backend: &dyn s3db::Backend, prefix: &str) -> u64 {
    let listed = backend.list_prefix(prefix).await.unwrap();
    assert_eq!(listed.len(), 1, "{listed:?}");
    listed[0].1
}

#[tokio::test]
async fn a_manifest_over_the_object_limit_is_refused_before_any_blob_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    const PROBE: usize = 100_000;
    const SEAL_OVERHEAD: u64 = 41;
    let max = s3db::MAX_OBJECT_BYTES as u64;

    publish_padded(backend.as_ref(), &cipher, dir.path(), "pkg-a", b"aaaa", PROBE)
        .await
        .unwrap();
    let probe_len = stored_size(backend.as_ref(), "artifacts/pkg/npm/pkg-a/versions/").await - SEAL_OVERHEAD;
    let exact = PROBE + usize::try_from(max - probe_len).unwrap();

    publish_padded(backend.as_ref(), &cipher, dir.path(), "pkg-b", b"bbbb", exact)
        .await
        .unwrap();
    assert_eq!(
        stored_size(backend.as_ref(), "artifacts/pkg/npm/pkg-b/versions/").await,
        max + SEAL_OVERHEAD
    );
    let blobs_before = backend.list_prefix("artifacts/blobs/").await.unwrap().len();
    let used_before = quota::used_bytes(backend.as_ref(), &cipher, &OWNER).await.unwrap();

    let err = publish_padded(backend.as_ref(), &cipher, dir.path(), "pkg-c", b"cccc", exact + 1)
        .await
        .unwrap_err();

    let refused = err.downcast_ref::<Refused>().unwrap();
    assert_eq!(
        refused,
        &Refused::ManifestTooLarge {
            size_bytes: max + 1,
            max_bytes: max
        }
    );
    assert_eq!(refused.status(), axum::http::StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        backend.list_prefix("artifacts/blobs/").await.unwrap().len(),
        blobs_before
    );
    assert_eq!(
        quota::used_bytes(backend.as_ref(), &cipher, &OWNER).await.unwrap(),
        used_before
    );
    assert!(
        backend
            .list_prefix("artifacts/pkg/npm/pkg-c/")
            .await
            .unwrap()
            .is_empty()
    );
    let (meta, _) = storage_package::get_package(backend.as_ref(), &cipher, "npm", "pkg-c")
        .await
        .unwrap();
    assert!(meta.is_none());
}

fn capped(max_versions_per_package: u64) -> Limits {
    Limits {
        max_versions_per_package,
        ..LIMITS
    }
}

/// Publishes `version` of `pkg` with one file holding `content`.
async fn publish_capped(
    backend: &dyn s3db::Backend,
    cipher: &s3db_crypto::Cipher,
    limits: &Limits,
    source: &std::path::Path,
    version: &str,
) -> anyhow::Result<storage_package::PackageVersionMeta> {
    package::publish_version(
        backend,
        cipher,
        limits,
        "npm",
        "pkg",
        NewPackageVersion {
            owner: &OWNER,
            version,
            files: vec![NewPackageFile {
                filename: "pkg.tgz",
                source,
                sha256: None,
            }],
            format_metadata: serde_json::json!({}),
            uploaded_by: "alice",
        },
    )
    .await
}

async fn write_source(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    tokio::fs::write(&path, name).await.unwrap();
    path
}

async fn version_count(backend: &dyn s3db::Backend, cipher: &s3db_crypto::Cipher) -> Option<u64> {
    let (meta, _) = storage_package::get_package(backend, cipher, "npm", "pkg")
        .await
        .unwrap();
    meta.unwrap().version_count
}

#[tokio::test]
async fn a_version_past_the_cap_is_refused_with_409_before_any_blob_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let limits = capped(2);
    for version in ["1.0.0", "1.0.1"] {
        let source = write_source(dir.path(), version).await;
        publish_capped(backend.as_ref(), &cipher, &limits, &source, version)
            .await
            .unwrap();
    }
    let blobs = backend.list_prefix("artifacts/blobs/").await.unwrap().len();
    let used = quota::used_bytes(backend.as_ref(), &cipher, &OWNER).await.unwrap();

    let source = write_source(dir.path(), "1.0.2").await;
    let err = publish_capped(backend.as_ref(), &cipher, &limits, &source, "1.0.2")
        .await
        .unwrap_err();

    let refused = err.downcast_ref::<Refused>().unwrap();
    assert_eq!(refused, &Refused::TooManyVersions { max_versions: 2 });
    assert_eq!(refused.status(), axum::http::StatusCode::CONFLICT);
    assert_eq!(backend.list_prefix("artifacts/blobs/").await.unwrap().len(), blobs);
    assert_eq!(
        quota::used_bytes(backend.as_ref(), &cipher, &OWNER).await.unwrap(),
        used
    );
    assert_eq!(version_count(backend.as_ref(), &cipher).await, Some(2));
}

#[tokio::test]
async fn concurrent_publishes_never_pass_the_version_cap() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let cipher = Arc::new(cipher);
    const RACERS: usize = 8;

    let mut tasks = Vec::with_capacity(RACERS);
    for racer in 0..RACERS {
        let version = format!("1.0.{racer}");
        let source = write_source(dir.path(), &version).await;
        let (backend, cipher) = (Arc::clone(&backend), Arc::clone(&cipher));
        tasks.push(tokio::spawn(async move {
            publish_capped(backend.as_ref(), &cipher, &capped(3), &source, &version).await
        }));
    }
    let mut published = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => published += 1,
            Err(err) => assert_eq!(
                err.downcast_ref::<Refused>(),
                Some(&Refused::TooManyVersions { max_versions: 3 })
            ),
        }
    }

    assert_eq!(published, 3);
    let stored = backend.list_prefix("artifacts/pkg/npm/pkg/versions/").await.unwrap();
    assert_eq!(stored.len(), 3);
    assert_eq!(version_count(backend.as_ref(), &cipher).await, Some(3));
    // The refused publishes stored no blob and kept no quota.
    assert_eq!(backend.list_prefix("artifacts/blobs/").await.unwrap().len(), 3);
    let records: u64 = stored.iter().map(|(_key, size)| size).sum();
    assert_eq!(
        quota::used_bytes(backend.as_ref(), &cipher, &OWNER).await.unwrap(),
        3 * 5 + records
    );
}

#[tokio::test]
async fn the_losers_of_a_version_race_give_their_slot_back() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let cipher = Arc::new(cipher);
    const RACERS: usize = 4;

    let mut tasks = Vec::with_capacity(RACERS);
    for racer in 0..RACERS {
        let source = write_source(dir.path(), &format!("racer-{racer}")).await;
        let (backend, cipher) = (Arc::clone(&backend), Arc::clone(&cipher));
        // Room for every racer's slot, so each loser is refused for the
        // version alone.
        tasks.push(tokio::spawn(async move {
            publish_capped(backend.as_ref(), &cipher, &capped(RACERS as u64), &source, "1.0.0").await
        }));
    }
    for task in tasks {
        if let Err(err) = task.await.unwrap() {
            assert_eq!(err.downcast_ref::<Refused>(), Some(&Refused::VersionExists));
        }
    }
    assert_eq!(version_count(backend.as_ref(), &cipher).await, Some(1));

    let source = write_source(dir.path(), "1.0.1").await;
    publish_capped(backend.as_ref(), &cipher, &capped(2), &source, "1.0.1")
        .await
        .unwrap();
    let source = write_source(dir.path(), "1.0.2").await;
    let err = publish_capped(backend.as_ref(), &cipher, &capped(2), &source, "1.0.2")
        .await
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<Refused>(),
        Some(&Refused::TooManyVersions { max_versions: 2 })
    );
}

#[tokio::test]
async fn a_package_stored_before_versions_were_counted_is_counted_by_listing() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let legacy = storage_package::PackageMeta {
        name: "pkg".to_string(),
        created_at: "1".to_string(),
        owner: Some(OWNER.clone()),
        version_count: None,
    };
    storage_package::put_package(backend.as_ref(), &cipher, "npm", "pkg", &legacy, None)
        .await
        .unwrap();
    for version in ["1.0.0", "1.0.1"] {
        let stored = storage_package::PackageVersionMeta {
            version: version.to_string(),
            ..Default::default()
        };
        storage_package::put_package_version(backend.as_ref(), &cipher, "npm", "pkg", &stored, None)
            .await
            .unwrap();
    }
    let source = write_source(dir.path(), "1.0.2").await;

    let err = publish_capped(backend.as_ref(), &cipher, &capped(2), &source, "1.0.2")
        .await
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<Refused>(),
        Some(&Refused::TooManyVersions { max_versions: 2 })
    );

    publish_capped(backend.as_ref(), &cipher, &capped(3), &source, "1.0.2")
        .await
        .unwrap();
    assert_eq!(version_count(backend.as_ref(), &cipher).await, Some(3));
}

/// A herd far larger than the cap, all on one package and one owner: every
/// publish writes the owner's usage counter at least once, so most of them
/// lose its compare-and-swap many times over. Each loser still gets a clean
/// refusal, never a storage error, and the cap and quota hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_herd_of_publishes_gets_clean_refusals_under_contention() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let cipher = Arc::new(cipher);
    const RACERS: usize = 48;

    let mut tasks = Vec::with_capacity(RACERS);
    for racer in 0..RACERS {
        let version = format!("1.0.{racer}");
        let source = write_source(dir.path(), &format!("{racer:04}")).await;
        let (backend, cipher) = (Arc::clone(&backend), Arc::clone(&cipher));
        tasks.push(tokio::spawn(async move {
            publish_capped(backend.as_ref(), &cipher, &capped(3), &source, &version).await
        }));
    }
    let mut published = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => published += 1,
            Err(err) => assert_eq!(
                err.downcast_ref::<Refused>(),
                Some(&Refused::TooManyVersions { max_versions: 3 }),
                "{err:#}"
            ),
        }
    }

    assert_eq!(published, 3);
    assert_eq!(version_count(backend.as_ref(), &cipher).await, Some(3));
    let stored = backend.list_prefix("artifacts/pkg/npm/pkg/versions/").await.unwrap();
    let records: u64 = stored.iter().map(|(_key, size)| size).sum();
    assert_eq!(
        quota::used_bytes(backend.as_ref(), &cipher, &OWNER).await.unwrap(),
        3 * 4 + records
    );
}
