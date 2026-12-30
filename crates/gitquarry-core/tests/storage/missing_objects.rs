//! Reads of objects that another process has deleted, many in a row, through
//! the whole stack of a server's backend.

use gitquarry_core::config::Config;
use gitquarry_core::storage::remote::Remote;
use gitquarry_core::storage::{Backend, Cas, build_server_backend};
use gitquarry_test_support::cipher;
use gitquarry_test_support::fake_s3::FakeS3;
use s3db::{BackendConfig, ErrorKind};
use std::path::Path;
use std::sync::Arc;

fn backend(dir: &Path, engine: &str, s3: Option<&FakeS3>) -> Arc<dyn Backend> {
    let path = dir.join(format!("{engine}.toml"));
    let bucket = dir.join(format!("{engine}-bucket"));
    std::fs::create_dir(&bucket).unwrap();
    gitquarry_test_support::private_file::write_private(
        &path,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = {engine:?}\nbucket = {:?}\npassphrase = \"unused\"\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();
    let mut config = Config::load_from(&path).unwrap().bucket("main").unwrap().clone();
    if let Some(s3) = s3 {
        config.backend = BackendConfig::S3(s3.params());
        config.resilience.local_dir = dir.join("spool");
    }
    build_server_backend(&config).unwrap().backend
}

/// They say nothing about the bucket, which would otherwise be taken for one that
/// is down, and every other read of the server refused with them.
#[tokio::test]
async fn packs_that_are_gone_dont_keep_the_rest_from_being_read() {
    let dir = tempfile::tempdir().unwrap();
    let s3 = FakeS3::start().await;
    for (name, endpoint) in [("files", None), ("redb", None), ("s3", Some(&s3))] {
        let engine = if endpoint.is_some() { "files" } else { name };
        let root = dir.path().join(name);
        std::fs::create_dir(&root).unwrap();
        let backend = backend(&root, engine, endpoint);
        assert_eq!(backend.put_cas("there", b"1".to_vec(), None).await.unwrap(), Cas::Ok);
        let remote = Remote::new(Arc::clone(&backend), "repos/r1".to_string(), cipher());

        for n in 0..10 {
            let gone = remote
                .download_pack(&format!("pack-{n:040x}"), &root)
                .await
                .unwrap_err();
            assert_eq!(ErrorKind::of(&gone), ErrorKind::NotFound, "{name}: {gone:#}");
        }

        // Not from the cache, which goes on answering.
        let read = backend.get_uncached("there").await;
        assert_eq!(read.unwrap().0, b"1", "{name}");
    }
}
