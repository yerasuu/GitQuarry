use gitquarry_core::storage::remote::*;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{backend, cipher, repo_config};
use s3db::{CacheConfig, CachedBackend};
use std::sync::Arc;

/// A `Remote` over `backend`, scoped to `prefix` — end-to-end exercise of
/// the streaming pipeline (`Cipher::seal_stream`/`open_stream` +
/// `Backend::put_stream`/`get_stream`) through the one driver this sandbox
/// can actually run, same spirit as a real push/clone against
/// `driver = "local"`. Takes a backend rather than a root because redb allows
/// only one open handle per file per process, so two `Remote`s on the same
/// bucket must share one.
fn test_remote(backend: &Arc<dyn Backend>, prefix: &str) -> Remote {
    Remote::new(backend.clone(), prefix.to_string(), cipher())
}

#[tokio::test]
async fn upload_pack_then_download_pack_roundtrips_through_local_backend() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket_dir.path());
    let remote = test_remote(&backend, "repos/team/proj");

    let src_dir = tempfile::tempdir().unwrap();
    let pack_path = src_dir.path().join("pack-abc.pack");
    let idx_path = src_dir.path().join("pack-abc.idx");
    // Multi-chunk-sized content (bigger than the crypto layer's own
    // chunk size) so this actually exercises the streaming path, not
    // just a single tiny chunk.
    let pack_bytes: Vec<u8> = (0..(4 * 1024 * 1024 + 777)).map(|i| (i % 256) as u8).collect();
    let idx_bytes = b"a small idx".to_vec();
    tokio::fs::write(&pack_path, &pack_bytes).await.unwrap();
    tokio::fs::write(&idx_path, &idx_bytes).await.unwrap();

    remote.upload_pack("pack-abc", &pack_path, &idx_path).await.unwrap();

    let dest_dir = tempfile::tempdir().unwrap();
    remote.download_pack("pack-abc", dest_dir.path()).await.unwrap();

    assert_eq!(
        tokio::fs::read(dest_dir.path().join("pack-abc.pack")).await.unwrap(),
        pack_bytes
    );
    assert_eq!(
        tokio::fs::read(dest_dir.path().join("pack-abc.idx")).await.unwrap(),
        idx_bytes
    );
}

#[tokio::test]
async fn upload_lfs_object_then_download_roundtrips_through_local_backend() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket_dir.path());
    let remote = test_remote(&backend, "repos/team/proj");
    let oid = "a".repeat(64);

    assert!(!remote.lfs_object_exists(&oid).await.unwrap());

    let src_dir = tempfile::tempdir().unwrap();
    let src_path = src_dir.path().join("blob.bin");
    let bytes: Vec<u8> = (0..(2 * 1024 * 1024 + 123)).map(|i| (i % 256) as u8).collect();
    tokio::fs::write(&src_path, &bytes).await.unwrap();

    remote.upload_lfs_object(&oid, &src_path).await.unwrap();
    assert!(remote.lfs_object_exists(&oid).await.unwrap());

    let dest_path = src_dir.path().join("downloaded.bin");
    remote.download_lfs_object(&oid, &dest_path).await.unwrap();
    assert_eq!(tokio::fs::read(&dest_path).await.unwrap(), bytes);
}

#[tokio::test]
async fn release_and_asset_roundtrip_and_delete_cleanly() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket_dir.path());
    let remote = test_remote(&backend, "repos/team/proj");

    assert_eq!(remote.get_release("v1.0").await.unwrap().1, None);
    assert_eq!(remote.list_release_tags().await.unwrap(), Vec::<String>::new());

    let release = ReleaseMeta {
        tag: "v1.0".to_string(),
        title: "First release".to_string(),
        notes: "notes here".to_string(),
        assets: Vec::new(),
        created_at: "2024-01-01T00:00:00Z".to_string(),
        created_by: "alice".to_string(),
        is_prerelease: false,
        is_draft: false,
        updated_at: None,
    };
    assert_eq!(remote.put_release(&release, None).await.unwrap(), Cas::Ok);
    // Creating again without the fresh etag must not silently overwrite.
    assert_eq!(remote.put_release(&release, None).await.unwrap(), Cas::Conflict);

    let (fetched, etag) = remote.get_release("v1.0").await.unwrap();
    assert_eq!(fetched.title, "First release");
    assert_eq!(remote.list_release_tags().await.unwrap(), vec!["v1.0".to_string()]);

    let src_dir = tempfile::tempdir().unwrap();
    let asset_path = src_dir.path().join("build.tar.gz");
    let asset_bytes = b"pretend release archive".to_vec();
    tokio::fs::write(&asset_path, &asset_bytes).await.unwrap();
    remote.upload_asset("v1.0", "build.tar.gz", &asset_path).await.unwrap();

    let dest_path = src_dir.path().join("downloaded.tar.gz");
    remote.download_asset("v1.0", "build.tar.gz", &dest_path).await.unwrap();
    assert_eq!(tokio::fs::read(&dest_path).await.unwrap(), asset_bytes);

    // A second, unrelated tag whose name is a string-prefix of this one
    // must never be touched by this tag's delete.
    let other = ReleaseMeta {
        tag: "v1.0.1".to_string(),
        ..release
    };
    let _ = remote.put_release(&other, None).await.unwrap();

    assert!(etag.is_some());

    remote.delete_release("v1.0").await.unwrap();
    assert_eq!(remote.get_release("v1.0").await.unwrap().1, None);
    assert!(remote.download_asset("v1.0", "build.tar.gz", &dest_path).await.is_err());
    // The other tag (a string-superset of "v1.0") survives untouched.
    assert!(remote.get_release("v1.0.1").await.unwrap().1.is_some());
}

/// Creates the release of `tag` with one asset, the way
/// `domain::release::add_asset` lays it out, and returns that asset's object.
async fn release_with_asset(remote: &Remote, tag: &str, dir: &std::path::Path) -> String {
    let filename = "tool.tar.gz";
    let object = unique_asset_object(filename);
    let source = dir.join(format!("{}.bin", tag.replace('/', "_")));
    tokio::fs::write(&source, tag.as_bytes()).await.unwrap();
    remote.upload_asset(tag, &object, &source).await.unwrap();
    let release = ReleaseMeta {
        tag: tag.to_string(),
        title: tag.to_string(),
        assets: vec![AssetMeta {
            filename: filename.to_string(),
            size: tag.len() as u64,
            sha256: String::new(),
            uploaded_at: String::new(),
            uploaded_by: "alice".to_string(),
            signature: None,
            signature_verified: false,
            object: Some(object.clone()),
        }],
        ..ReleaseMeta::default()
    };
    assert_eq!(remote.put_release(&release, None).await.unwrap(), Cas::Ok);
    object
}

async fn assert_release_intact(remote: &Remote, tag: &str, object: &str, dir: &std::path::Path) {
    let (release, etag) = remote.get_release(tag).await.unwrap();
    assert!(etag.is_some(), "release {tag} was deleted");
    assert_eq!(release.assets.len(), 1);
    let dest = dir.join("check.bin");
    remote.download_asset(tag, object, &dest).await.unwrap();
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), tag.as_bytes());
}

#[tokio::test]
async fn delete_release_leaves_releases_of_tags_nested_under_its_name() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket_dir.path());
    let remote = test_remote(&backend, "repos/team/proj");
    let dir = tempfile::tempdir().unwrap();

    let v1 = release_with_asset(&remote, "v1", dir.path()).await;
    let rc1 = release_with_asset(&remote, "v1/rc1", dir.path()).await;
    // Its meta sits right inside `v1`'s own `assets/` directory.
    let nested = release_with_asset(&remote, "v1/assets", dir.path()).await;

    remote.delete_release("v1").await.unwrap();

    assert_eq!(remote.get_release("v1").await.unwrap().1, None);
    assert!(
        remote
            .download_asset("v1", &v1, &dir.path().join("gone.bin"))
            .await
            .is_err()
    );
    assert_release_intact(&remote, "v1/rc1", &rc1, dir.path()).await;
    assert_release_intact(&remote, "v1/assets", &nested, dir.path()).await;
    assert_eq!(
        remote.list_release_tags().await.unwrap(),
        vec!["v1/assets".to_string(), "v1/rc1".to_string()]
    );
}

#[tokio::test]
async fn delete_release_of_a_nested_tag_leaves_its_parent() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket_dir.path());
    let remote = test_remote(&backend, "repos/team/proj");
    let dir = tempfile::tempdir().unwrap();

    let v1 = release_with_asset(&remote, "v1", dir.path()).await;
    let rc1 = release_with_asset(&remote, "v1/rc1", dir.path()).await;
    let nested = release_with_asset(&remote, "v1/assets", dir.path()).await;

    remote.delete_release("v1/rc1").await.unwrap();
    remote.delete_release("v1/assets").await.unwrap();

    assert_eq!(remote.get_release("v1/rc1").await.unwrap().1, None);
    assert_eq!(remote.get_release("v1/assets").await.unwrap().1, None);
    assert!(
        remote
            .download_asset("v1/rc1", &rc1, &dir.path().join("gone.bin"))
            .await
            .is_err()
    );
    assert!(
        remote
            .download_asset("v1/assets", &nested, &dir.path().join("gone.bin"))
            .await
            .is_err()
    );
    assert_release_intact(&remote, "v1", &v1, dir.path()).await;
    assert_eq!(remote.list_release_tags().await.unwrap(), vec!["v1".to_string()]);
}

#[tokio::test]
async fn delete_release_twice_or_of_a_missing_release_succeeds() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket_dir.path());
    let remote = test_remote(&backend, "repos/team/proj");
    let dir = tempfile::tempdir().unwrap();

    release_with_asset(&remote, "v1", dir.path()).await;
    remote.delete_release("v1").await.unwrap();
    remote.delete_release("v1").await.unwrap();
    remote.delete_release("never-released").await.unwrap();
    assert_eq!(remote.list_release_tags().await.unwrap(), Vec::<String>::new());
}

/// The S3 driver answers a delete the bucket refused with `Ok`.
#[tokio::test]
async fn delete_release_fails_when_the_bucket_keeps_its_metadata() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket_dir.path());
    let dir = tempfile::tempdir().unwrap();
    release_with_asset(&test_remote(&backend, "repos/team/proj"), "v1", dir.path()).await;

    let refusing = Undeletable::over(backend, "repos/team/proj/releases/v1/meta.json");
    assert!(
        test_remote(&refusing, "repos/team/proj")
            .delete_release("v1")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn delete_release_takes_the_asset_added_meanwhile_too() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket_dir.path());
    let remote = test_remote(&backend, "repos/team/proj");
    let dir = tempfile::tempdir().unwrap();
    release_with_asset(&remote, "v1", dir.path()).await;
    let source = dir.path().join("late.bin");
    tokio::fs::write(&source, b"late").await.unwrap();
    let upload = async move {
        remote.upload_asset("v1", "late-object", &source).await.unwrap();
        let (mut release, etag) = remote.get_release("v1").await.unwrap();
        let late = AssetMeta {
            object: Some("late-object".to_string()),
            filename: "late.bin".to_string(),
            size: 4,
            sha256: String::new(),
            uploaded_at: String::new(),
            uploaded_by: "bob".to_string(),
            signature: None,
            signature_verified: false,
        };
        release.assets.push(late);
        assert_eq!(remote.put_release(&release, etag.as_deref()).await.unwrap(), Cas::Ok);
    };
    let racing = Arc::new(Interrupted::new(
        Arc::clone(&backend),
        Before::Delete,
        "repos/team/proj/releases/v1/meta.json",
        upload,
    ));

    let deleting: Arc<dyn Backend> = Arc::clone(&racing) as _;
    test_remote(&deleting, "repos/team/proj")
        .delete_release("v1")
        .await
        .unwrap();

    assert!(racing.happened().await);
    assert_eq!(backend.list_prefix("repos/team/proj/releases/").await.unwrap(), []);
}

/// Another instance created the release while this one still remembers that
/// there was none.
#[tokio::test]
async fn delete_release_spares_the_assets_of_one_it_cannot_see_yet() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket_dir.path());
    let dir = tempfile::tempdir().unwrap();
    let cached: Arc<dyn Backend> = Arc::new(CachedBackend::new(Arc::clone(&backend), CacheConfig::default()));
    let stale = test_remote(&cached, "repos/team/proj");
    assert_eq!(stale.get_release("v1").await.unwrap().1, None);
    let remote = test_remote(&backend, "repos/team/proj");
    let object = release_with_asset(&remote, "v1", dir.path()).await;
    assert_eq!(stale.get_release("v1").await.unwrap().1, None);

    assert!(stale.delete_release("v1").await.is_err());
    assert_release_intact(&remote, "v1", &object, dir.path()).await;
}

#[tokio::test]
async fn delete_release_with_unreadable_meta_fails_and_deletes_nothing() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket_dir.path());
    let remote = test_remote(&backend, "repos/team/proj");
    let dir = tempfile::tempdir().unwrap();

    let object = release_with_asset(&remote, "v1", dir.path()).await;
    let meta_key = "repos/team/proj/releases/v1/meta.json";
    let (_, etag) = backend.get(meta_key).await.unwrap();
    assert_eq!(
        backend
            .put_cas(meta_key, b"not sealed".to_vec(), etag.as_deref())
            .await
            .unwrap(),
        Cas::Ok
    );

    assert!(remote.delete_release("v1").await.is_err());

    let (body, _) = backend.get(meta_key).await.unwrap();
    assert_eq!(body, b"not sealed");
    let dest = dir.path().join("kept.bin");
    remote.download_asset("v1", &object, &dest).await.unwrap();
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), b"v1");
}

#[tokio::test]
async fn copy_contents_to_reencrypts_a_pack_into_a_new_prefix() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket_dir.path());
    let src_remote = test_remote(&backend, "repos/alice/proj");
    let dest_remote = test_remote(&backend, "repos/bob/proj");
    let _ = src_remote.put_manifest(&Manifest::default(), None).await.unwrap();

    let src_dir = tempfile::tempdir().unwrap();
    let pack_path = src_dir.path().join("pack-xyz.pack");
    let idx_path = src_dir.path().join("pack-xyz.idx");
    let pack_bytes: Vec<u8> = (0..(2 * 1024 * 1024 + 42)).map(|i| (i * 7 % 256) as u8).collect();
    tokio::fs::write(&pack_path, &pack_bytes).await.unwrap();
    tokio::fs::write(&idx_path, b"idx").await.unwrap();
    src_remote.upload_pack("pack-xyz", &pack_path, &idx_path).await.unwrap();

    src_remote.copy_contents_to(&dest_remote, |_| true).await.unwrap();

    let dest_dir = tempfile::tempdir().unwrap();
    dest_remote.download_pack("pack-xyz", dest_dir.path()).await.unwrap();
    assert_eq!(
        tokio::fs::read(dest_dir.path().join("pack-xyz.pack")).await.unwrap(),
        pack_bytes
    );
}

/// The packs are sealed with `Cipher::seal_stream` and every small JSON entity
/// with the plain `Cipher::seal`, which `open_stream` can't read, so each has
/// to come out of one copy re-encrypted its own way. The manifest and the
/// config stay behind, and so does what the caller skips.
#[tokio::test]
async fn copy_contents_to_reencrypts_both_formats_and_leaves_the_identity_behind() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket_dir.path());
    let src_remote = test_remote(&backend, "repos/alice");
    let dest_remote = test_remote(&backend, "repos/bob");
    let _ = src_remote.put_manifest(&Manifest::default(), None).await.unwrap();
    let small = |remote: &str, name: &str| format!("repos/{remote}/{name}");
    repo_config(
        backend.as_ref(),
        &cipher(),
        &Uid::from("alice".to_string()),
        "alice/proj",
    )
    .await;
    for name in ["issues/1/meta.json", "mirrors/m1.json"] {
        let key = small("alice", name);
        let sealed = cipher()
            .seal(&key, b"{}", gitquarry_core::crypto::CompressionStrategy::None)
            .unwrap();
        let _ = backend.put_cas(&key, sealed, None).await.unwrap();
    }

    let src_dir = tempfile::tempdir().unwrap();
    let pack_path = src_dir.path().join("pack-abc.pack");
    let idx_path = src_dir.path().join("pack-abc.idx");
    tokio::fs::write(&pack_path, b"pretend pack bytes").await.unwrap();
    tokio::fs::write(&idx_path, b"pretend idx bytes").await.unwrap();
    src_remote.upload_pack("pack-abc", &pack_path, &idx_path).await.unwrap();

    src_remote
        .copy_contents_to(&dest_remote, |suffix| !suffix.starts_with("mirrors/"))
        .await
        .unwrap();

    let mut copied: Vec<String> = backend
        .list_prefix("repos/bob/")
        .await
        .unwrap()
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    copied.sort();
    assert_eq!(
        copied,
        [
            small("bob", "issues/1/meta.json"),
            small("bob", "objects/pack/pack-abc.idx"),
            small("bob", "objects/pack/pack-abc.pack"),
        ]
    );
    let (sealed, _) = backend.get(&copied[0]).await.unwrap();
    assert_eq!(cipher().open(&copied[0], &sealed).unwrap(), b"{}");
    let dest_dir = tempfile::tempdir().unwrap();
    dest_remote.download_pack("pack-abc", dest_dir.path()).await.unwrap();
    assert_eq!(
        tokio::fs::read(dest_dir.path().join("pack-abc.pack")).await.unwrap(),
        b"pretend pack bytes"
    );
}

#[tokio::test]
async fn list_release_tags_does_not_mistake_a_legacy_meta_json_asset_for_a_release() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let backend = backend(bucket_dir.path());
    let remote = test_remote(&backend, "repos/team/proj");
    let dir = tempfile::tempdir().unwrap();

    // Stored before `AssetMeta::object` existed: the object is the filename.
    let source = dir.path().join("meta.json");
    tokio::fs::write(&source, b"{}").await.unwrap();
    remote.upload_asset("v1", "meta.json", &source).await.unwrap();
    let release = ReleaseMeta {
        tag: "v1".to_string(),
        assets: vec![AssetMeta {
            filename: "meta.json".to_string(),
            size: 2,
            sha256: String::new(),
            uploaded_at: String::new(),
            uploaded_by: "alice".to_string(),
            signature: None,
            signature_verified: false,
            object: None,
        }],
        ..ReleaseMeta::default()
    };
    let _ = remote.put_release(&release, None).await.unwrap();
    release_with_asset(&remote, "v1/rc1", dir.path()).await;

    assert_eq!(
        remote.list_release_tags().await.unwrap(),
        vec!["v1".to_string(), "v1/rc1".to_string()]
    );
}

#[test]
fn a_release_meta_written_before_updated_at_reads_and_writes_back_the_same() {
    let old = r#"{"tag":"v1.0","title":"First","notes":"n","assets":[],"created_at":"2024-01-01T00:00:00Z","created_by":"alice","is_prerelease":false,"is_draft":false}"#;
    let release: ReleaseMeta = serde_json::from_str(old).unwrap();
    assert_eq!(release.updated_at, None);
    assert_eq!(serde_json::to_string(&release).unwrap(), old);
}
