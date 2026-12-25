use gitquarry_artifacts::config::Limits;
use gitquarry_artifacts::domain::package::{self as domain, NewPackageFile, NewPackageVersion};
use gitquarry_artifacts::storage::blob;
use gitquarry_artifacts::storage::package::{self, PackageFile, PackageMeta, PackageVersionMeta};
use gitquarry_artifacts::storage::reclaim::Removals;
use gitquarry_wire::Uid;
use gitquarry_wire::artifacts::NamespaceOwner;
use s3db::{Cas, LocalBackend, LocalEngine, LocalParams};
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

fn test_backend_and_cipher(root: &std::path::Path) -> (Arc<dyn s3db::Backend>, Arc<s3db_crypto::Cipher>) {
    let backend: Arc<dyn s3db::Backend> = Arc::new(LocalBackend::new(&LocalParams {
        bucket: root.to_string_lossy().to_string(),
        engine: LocalEngine::Redb,
    }));
    let cipher = Arc::new(s3db_crypto::Cipher::derive("test passphrase", &[59u8; s3db_crypto::SALT_LEN]).unwrap());
    (backend, cipher)
}

fn meta(name: &str) -> PackageMeta {
    PackageMeta {
        name: name.to_string(),
        created_at: "123".to_string(),
        ..Default::default()
    }
}

fn version(v: &str, files: Vec<PackageFile>) -> PackageVersionMeta {
    PackageVersionMeta {
        version: v.to_string(),
        files,
        format_metadata: serde_json::json!({}),
        uploaded_by: "alice".to_string(),
        uploaded_at: "123".to_string(),
    }
}

fn file(filename: &str, sha256: &str) -> PackageFile {
    PackageFile {
        filename: filename.to_string(),
        sha256: sha256.to_string(),
        size: 1,
    }
}

const BAD_NAMES: [&str; 12] = [
    "",
    "../x",
    "a/../b",
    "a%2fb",
    "a/b",
    "a\0b",
    ".hidden",
    "_leading",
    "@scope",
    "@scope/a/b",
    "meta",
    "tags",
];

#[tokio::test]
async fn package_names_that_would_escape_their_collection_are_rejected_before_any_write() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let too_long = "a".repeat(215);
    for name in BAD_NAMES.into_iter().chain([too_long.as_str()]) {
        assert!(
            package::put_package(backend.as_ref(), &cipher, "npm", name, &meta(name), None)
                .await
                .is_err(),
            "put_package accepted {name:?}"
        );
        assert!(
            package::put_package_version(
                backend.as_ref(),
                &cipher,
                "raw",
                name,
                &version("1.0.0", Vec::new()),
                None
            )
            .await
            .is_err(),
            "put_package_version accepted {name:?}"
        );
        assert!(package::get_tags(backend.as_ref(), &cipher, "npm", name).await.is_err());
        assert!(
            package::delete_package(backend.as_ref(), "npm", name, "etag")
                .await
                .is_err()
        );
    }
    assert!(
        package::list_packages(backend.as_ref(), &cipher, "npm", None, package::MAX_PAGE_LEN)
            .await
            .unwrap()
            .items
            .is_empty()
    );
}

#[tokio::test]
async fn formats_outside_the_closed_list_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    for format in ["", "maven", "NPM", "npm/../raw", "../npm", "npm\0"] {
        assert!(
            package::put_package(backend.as_ref(), &cipher, format, "pkg", &meta("pkg"), None)
                .await
                .is_err(),
            "accepted format {format:?}"
        );
        assert!(
            package::list_packages(backend.as_ref(), &cipher, format, None, 1)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn npm_scopes_and_lowercase_are_npm_only() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    for (format, name) in [("npm", "Left-Pad"), ("npm", "@Scope/pkg"), ("raw", "@scope/pkg")] {
        assert!(
            package::put_package(backend.as_ref(), &cipher, format, name, &meta(name), None)
                .await
                .is_err(),
            "accepted {format}:{name}"
        );
    }
}

#[tokio::test]
async fn normal_names_including_npm_scopes_are_accepted_and_listed() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    for name in ["left-pad", "@babel/core", "lodash.merge", "a", &"a".repeat(214)] {
        assert_eq!(
            package::put_package(backend.as_ref(), &cipher, "npm", name, &meta(name), None)
                .await
                .unwrap(),
            Cas::Ok,
            "rejected {name:?}"
        );
    }
    assert_eq!(
        package::put_package(backend.as_ref(), &cipher, "raw", "MyTool_2", &meta("MyTool_2"), None)
            .await
            .unwrap(),
        Cas::Ok
    );
    let listed = package::list_packages(backend.as_ref(), &cipher, "npm", None, package::MAX_PAGE_LEN)
        .await
        .unwrap()
        .items;
    assert!(listed.iter().any(|p| p.name == "@babel/core"));
    assert_eq!(listed.len(), 5);
}

#[tokio::test]
async fn versions_filenames_and_hashes_are_checked_before_the_version_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let sha = "0".repeat(64);
    for v in ["", "../1", "1/0", "1%2f0", "1\0", ".1", &"1".repeat(129)] {
        assert!(
            package::put_package_version(backend.as_ref(), &cipher, "npm", "pkg", &version(v, Vec::new()), None)
                .await
                .is_err(),
            "accepted version {v:?}"
        );
        assert!(
            package::get_package_version(backend.as_ref(), &cipher, "npm", "pkg", v)
                .await
                .is_err()
        );
    }
    let short_sha = "0".repeat(63);
    let upper_sha = "A".repeat(64);
    let bad_files = [
        file("../etc/passwd", &sha),
        file("a/b.tgz", &sha),
        file("a\\b.tgz", &sha),
        file("a%2fb.tgz", &sha),
        file("a\0.tgz", &sha),
        file(".tgz", &sha),
        file(&"a".repeat(256), &sha),
        file("pkg.tgz", &short_sha),
        file("pkg.tgz", &upper_sha),
        file("pkg.tgz", "../../conf/global"),
    ];
    for bad in bad_files {
        let label = format!("{:?} / {:?}", bad.filename, bad.sha256);
        assert!(
            package::put_package_version(
                backend.as_ref(),
                &cipher,
                "npm",
                "pkg",
                &version("1.0.0", vec![bad]),
                None
            )
            .await
            .is_err(),
            "accepted file {label}"
        );
    }
    assert!(
        package::list_package_versions(backend.as_ref(), &cipher, "npm", "pkg", None, package::MAX_PAGE_LEN)
            .await
            .unwrap()
            .items
            .is_empty()
    );

    let ok = version("1.0.0-rc.1+build.5", vec![file("pkg-1.0.0.tgz", &sha)]);
    assert_eq!(
        package::put_package_version(backend.as_ref(), &cipher, "npm", "pkg", &ok, None)
            .await
            .unwrap(),
        Cas::Ok
    );
}

#[tokio::test]
async fn blob_hashes_must_be_exactly_64_lowercase_hex() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let source = dir.path().join("source.bin");
    tokio::fs::write(&source, b"hello world").await.unwrap();
    let hashed = blob::hash_source(&source, None, LIMITS.max_blob_bytes).await.unwrap();
    blob::upload_blob(backend.as_ref(), &cipher, &hashed).await.unwrap();
    let digest = hashed.sha256().to_string();

    let dest = dir.path().join("dest.bin");
    let short = &digest[..8];
    let upper = digest.to_ascii_uppercase();
    let traversal = format!("../{}", &digest[3..]);
    for bad in [short, upper.as_str(), traversal.as_str(), ""] {
        assert!(
            blob::blob_exists(backend.as_ref(), bad).await.is_err(),
            "accepted {bad:?}"
        );
        assert!(
            blob::download_blob(backend.as_ref(), &cipher, bad, &dest)
                .await
                .is_err()
        );
    }
    assert!(blob::blob_exists(backend.as_ref(), &digest).await.unwrap());
}

#[tokio::test]
async fn publish_refuses_a_bad_filename_before_uploading_any_blob() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, cipher) = test_backend_and_cipher(dir.path());
    let source = dir.path().join("payload.bin");
    tokio::fs::write(&source, b"payload").await.unwrap();
    let new = NewPackageVersion {
        owner: &OWNER,
        version: "1.0.0",
        files: vec![
            NewPackageFile {
                filename: "ok.tgz",
                source: &source,
                sha256: None,
            },
            NewPackageFile {
                filename: "../evil.tgz",
                source: &source,
                sha256: None,
            },
        ],
        format_metadata: serde_json::json!({}),
        uploaded_by: "alice",
    };
    assert!(
        domain::publish_version(
            backend.as_ref(),
            &cipher,
            &Removals::default(),
            &LIMITS,
            "npm",
            "pkg",
            new
        )
        .await
        .is_err()
    );
    assert!(
        package::get_package(backend.as_ref(), &cipher, "npm", "pkg")
            .await
            .unwrap()
            .0
            .is_none()
    );
    let payload_sha = {
        use sha2::Digest;
        sha2::Sha256::digest(b"payload")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    assert!(!blob::blob_exists(backend.as_ref(), &payload_sha).await.unwrap());
}
