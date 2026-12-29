//! Packages with a part of their name ending in `.json`, on a store that
//! hides nested keys as MinIO does, where `s3db` refuses to create a record
//! below such a part, and on buckets that hold records of both kinds.

use gitquarry_artifacts::config::Limits;
use gitquarry_artifacts::domain::package::{NewPackageFile, NewPackageVersion, publish_version};
use gitquarry_artifacts::domain::removal::{self, Removed, Target};
use gitquarry_artifacts::error::Refused;
use gitquarry_artifacts::storage::package::{self, MAX_PAGE_LEN, PackageTags};
use gitquarry_artifacts::storage::reclaim::Removals;
use gitquarry_artifacts::storage::{blob, quota};
use gitquarry_test_support::cipher;
use gitquarry_test_support::fake_s3::FakeS3;
use gitquarry_wire::Uid;
use gitquarry_wire::artifacts::NamespaceOwner;
use s3db::{Backend, BackendConfig, Cas};
use std::collections::BTreeMap;
use std::sync::Arc;

const LIMITS: Limits = Limits {
    max_blob_bytes: 1 << 20,
    quota_bytes: 1 << 20,
    max_versions_per_package: 1000,
    max_packument_bytes: 64 << 20,
    max_concurrent_downloads: 16,
    max_concurrent_publishes: 4,
    download_idle_timeout_secs: 60,
};

const NAMES: [(&str, &str); 5] = [
    ("npm", "plain"),
    ("npm", "tsconfig.json"),
    ("npm", "@acme.json/tool"),
    ("npm", "@acme.json/tsconfig.json"),
    ("raw", "Data.json"),
];

fn alice() -> NamespaceOwner {
    NamespaceOwner::User(Uid::from("a".repeat(32)))
}

fn open(bucket: &FakeS3) -> Arc<dyn Backend> {
    gitquarry_config::open_bucket(&BackendConfig::S3(bucket.params())).unwrap()
}

/// One package, as a process of its own sees it.
struct Package<'a> {
    backend: &'a dyn Backend,
    removals: Removals,
    format: &'a str,
    name: &'a str,
}

impl<'a> Package<'a> {
    fn new(backend: &'a dyn Backend, format: &'a str, name: &'a str) -> Self {
        Package {
            backend,
            removals: Removals::default(),
            format,
            name,
        }
    }

    async fn publish(&self, version: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let source = tempfile::NamedTempFile::new()?;
        std::fs::write(source.path(), bytes)?;
        let new = NewPackageVersion {
            owner: &alice(),
            version,
            files: vec![NewPackageFile {
                filename: "file.tgz",
                source: source.path(),
                sha256: None,
            }],
            format_metadata: serde_json::Value::Null,
            uploaded_by: "alice",
            guard: None,
        };
        let (format, name) = (self.format, self.name);
        publish_version(self.backend, &cipher(), &self.removals, &LIMITS, format, name, new).await?;
        Ok(())
    }

    /// The sha256 of the version's file.
    async fn blob_of(&self, version: &str) -> Option<String> {
        let cipher = cipher();
        let read = package::get_package_version(self.backend, &cipher, self.format, self.name, version);
        read.await.unwrap().0.map(|meta| meta.files[0].sha256.clone())
    }

    async fn versions(&self) -> Vec<String> {
        let (format, name, cipher) = (self.format, self.name, cipher());
        let page = package::list_package_versions(self.backend, &cipher, format, name, None, MAX_PAGE_LEN);
        page.await.unwrap().items.into_iter().map(|meta| meta.version).collect()
    }

    async fn delete(&self, version: Option<&str>) -> Removed {
        let owner = alice();
        let target = Target {
            owner: &owner,
            format: self.format,
            name: self.name,
        };
        let mut removed = Removed::default();
        let (backend, cipher, removals) = (self.backend, cipher(), &self.removals);
        match version {
            Some(version) => removal::delete_version(backend, &cipher, removals, &target, version, &mut removed).await,
            None => removal::delete_package(backend, &cipher, removals, &target, &mut removed).await,
        }
        .unwrap();
        removed
    }
}

#[tokio::test]
async fn a_package_named_in_json_is_published_listed_and_deleted_on_minio_as_elsewhere() {
    for on_minio in [false, true] {
        for (format, name) in NAMES {
            let case = format!("{format} {name} on_minio={on_minio}");
            let bucket = FakeS3::start().await;
            if on_minio {
                bucket.hide_nested_keys();
            }
            let backend = open(&bucket);
            let pkg = Package::new(backend.as_ref(), format, name);
            for version in ["1.0.0", "2.0.0"] {
                let published = pkg.publish(version, version.as_bytes()).await;
                published.unwrap_or_else(|e| panic!("{case}: {e:#}"));
            }
            let again = pkg.publish("1.0.0", b"other").await.unwrap_err();
            assert_eq!(again.downcast_ref(), Some(&Refused::VersionExists), "{case}");
            assert_eq!(pkg.versions().await, ["1.0.0", "2.0.0"], "{case}");

            let listed = package::list_packages(pkg.backend, &cipher(), format, None, MAX_PAGE_LEN).await;
            let listed: Vec<_> = listed.unwrap().items.into_iter().map(|meta| meta.name).collect();
            assert_eq!(listed, [name], "{case}");

            let tags = PackageTags(BTreeMap::from([("latest".to_string(), "2.0.0".to_string())]));
            let tagged = package::put_tags(pkg.backend, &cipher(), format, name, &tags, None).await;
            assert_eq!(tagged.unwrap(), Cas::Ok, "{case}");

            assert_eq!(pkg.delete(Some("2.0.0")).await.versions, ["2.0.0"], "{case}");
            let (tags, _) = package::get_tags(pkg.backend, &cipher(), format, name).await.unwrap();
            assert_eq!(tags.0["latest"], "1.0.0", "{case}");

            assert!(pkg.delete(None).await.package, "{case}");
            assert_eq!(pkg.blob_of("1.0.0").await, None, "{case}");
            let used = quota::used_bytes(pkg.backend, &cipher(), &alice()).await;
            assert_eq!(used.unwrap(), 0, "{case}");
        }
    }
}

#[tokio::test]
async fn a_blob_that_a_package_named_in_json_uses_outlives_its_other_users_on_minio() {
    let bucket = FakeS3::start().await;
    bucket.hide_nested_keys();
    let backend = open(&bucket);
    let kept = Package::new(backend.as_ref(), "npm", "@acme.json/tsconfig.json");
    let other = Package::new(backend.as_ref(), "npm", "other");
    kept.publish("1.0.0", b"shared").await.unwrap();
    other.publish("1.0.0", b"shared").await.unwrap();

    let _ = other.delete(None).await;

    let sha256 = kept.blob_of("1.0.0").await.unwrap();
    assert!(blob::blob_exists(backend.as_ref(), &sha256).await.unwrap());
}

/// Releases up to 0.7 stored these on MinIO under the plain name.
#[tokio::test]
async fn a_version_minio_took_before_such_names_were_refused_stays_listed_and_taken() {
    for (format, name) in NAMES {
        let bucket = FakeS3::start().await;
        let before = open(&bucket);
        Package::new(before.as_ref(), format, name)
            .publish("1.0.0", b"old")
            .await
            .unwrap();
        bucket.hide_nested_keys();
        // What the store does is found out once per opened bucket.
        let backend = open(&bucket);
        let pkg = Package::new(backend.as_ref(), format, name);

        pkg.publish("2.0.0", b"new").await.unwrap();

        assert_eq!(pkg.versions().await, ["1.0.0", "2.0.0"], "{name}");
        let again = pkg.publish("1.0.0", b"other").await.unwrap_err();
        assert_eq!(again.downcast_ref(), Some(&Refused::VersionExists), "{name}");
        assert_eq!(pkg.delete(Some("1.0.0")).await.versions, ["1.0.0"], "{name}");
        assert_eq!(pkg.blob_of("1.0.0").await, None, "{name}");
    }
}

#[tokio::test]
async fn a_bucket_copied_from_minio_keeps_its_versions_and_takes_more() {
    let minio = FakeS3::start().await;
    minio.hide_nested_keys();
    let source = open(&minio);
    for (format, name) in NAMES {
        let pkg = Package::new(source.as_ref(), format, name);
        for version in ["1.0.0", "3.0.0"] {
            pkg.publish(version, version.as_bytes()).await.unwrap();
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let copy = gitquarry_test_support::backend(dir.path());
    for (key, _) in source.list_prefix("artifacts/").await.unwrap() {
        let (body, _) = source.get(&key).await.unwrap();
        assert_eq!(copy.put_cas(&key, body, None).await.unwrap(), Cas::Ok);
    }

    for (format, name) in NAMES {
        let pkg = Package::new(copy.as_ref(), format, name);
        for version in ["2.0.0", "2.0.0-rc.1"] {
            pkg.publish(version, version.as_bytes()).await.unwrap();
        }
        let again = pkg.publish("1.0.0", b"other").await.unwrap_err();
        assert_eq!(again.downcast_ref(), Some(&Refused::VersionExists), "{name}");

        let cipher = cipher();
        let mut paged = Vec::new();
        let mut after = None;
        loop {
            let page = package::list_package_versions(copy.as_ref(), &cipher, format, name, after.as_deref(), 1);
            let page = page.await.unwrap();
            paged.extend(page.items.into_iter().map(|meta| meta.version));
            after = page.next_after;
            if after.is_none() {
                break;
            }
        }
        // The order of the keys, where `2.0.0-rc.1.json` is before `2.0.0.json`.
        assert_eq!(paged, ["1.0.0", "2.0.0-rc.1", "2.0.0", "3.0.0"], "{name}");

        let removed = pkg.delete(None).await;
        assert_eq!(removed.versions, paged, "{name}");
        assert!(removed.package, "{name}");
    }
    let used = quota::used_bytes(copy.as_ref(), &cipher(), &alice()).await;
    assert_eq!(used.unwrap(), 0);
    assert!(copy.list_prefix("artifacts/pkg/").await.unwrap().is_empty());
}
