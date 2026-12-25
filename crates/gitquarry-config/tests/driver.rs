//! What `open_bucket` adds to the engine's own drivers.

use gitquarry_config::open_bucket;
use gitquarry_test_support::fake_s3::FakeS3;
use s3db::{Backend, BackendConfig, Cas, LocalEngine, LocalParams};
use std::sync::Arc;

/// Over an endpoint that deletes whatever `If-Match` says.
async fn driver(allow_unconditional_delete: bool) -> Arc<dyn Backend> {
    let mut params = FakeS3::start().await.params();
    params.allow_unconditional_delete = allow_unconditional_delete;
    open_bucket(&BackendConfig::S3(params)).unwrap()
}

async fn stored(backend: &dyn Backend, key: &str) -> String {
    assert_eq!(backend.put_cas(key, b"a claim".to_vec(), None).await.unwrap(), Cas::Ok);
    backend.get(key).await.unwrap().1.unwrap()
}

#[tokio::test]
async fn a_delete_the_endpoint_cannot_condition_is_refused_and_names_the_key_to_set() {
    let backend = driver(false).await;
    let etag = stored(backend.as_ref(), "claims/a").await;

    let refused = backend.delete_cas("claims/a", &etag).await.unwrap_err();

    assert!(
        format!("{refused:#}").contains("allow_unconditional_delete"),
        "{refused:#}"
    );
    assert!(backend.get("claims/a").await.unwrap().1.is_some());
}

/// Straight on the driver, which is how claims and versions are removed and
/// what s3db's own handling of the key leaves out.
#[tokio::test]
async fn with_the_key_set_only_the_version_that_was_read_is_deleted() {
    let backend = driver(true).await;
    let etag = stored(backend.as_ref(), "claims/a").await;

    assert_eq!(
        backend.delete_cas("claims/a", "\"other\"").await.unwrap(),
        Cas::Conflict
    );
    assert!(backend.get("claims/a").await.unwrap().1.is_some());

    assert_eq!(backend.delete_cas("claims/a", &etag).await.unwrap(), Cas::Ok);
    assert!(backend.get("claims/a").await.unwrap().1.is_none());
}

/// Buckets on this engine hold the instance's own federation secrets under a
/// key with an empty segment.
#[tokio::test]
async fn the_files_engine_stores_and_deletes_a_key_with_an_empty_segment() {
    let dir = tempfile::tempdir().unwrap();
    #[allow(deprecated)]
    let engine = LocalEngine::Files;
    let params = LocalParams::new(dir.path().to_string_lossy(), engine);
    let backend = open_bucket(&BackendConfig::Local(params)).unwrap();

    let etag = stored(backend.as_ref(), "tokens//peer.json").await;

    assert_eq!(
        backend.get("tokens/peer.json").await.unwrap().1.as_deref(),
        Some(etag.as_str())
    );
    assert_eq!(backend.delete_cas("tokens//peer.json", &etag).await.unwrap(), Cas::Ok);
    assert!(backend.get("tokens//peer.json").await.unwrap().1.is_none());
}
