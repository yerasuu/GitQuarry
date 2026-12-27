//! `delete_cas` on an endpoint without conditional deletes, through all that a server
//! puts between itself and a bucket.

use gitquarry_core::config::BucketConfig;
use gitquarry_core::storage::{Cas, build_backend};
use gitquarry_test_support::fake_s3::FakeS3;
use s3db::BackendConfig;

/// A retry finds its own marker in place of the version it was to delete.
#[tokio::test]
async fn a_delete_whose_answer_is_lost_is_not_a_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = FakeS3::start().await;
    let mut resilience = s3db::ResilienceConfig::default();
    resilience.local_dir = dir.path().to_path_buf();
    let backend = build_backend(&BucketConfig {
        backend: BackendConfig::S3(endpoint.params()),
        passphrase: "passphrase".to_string().into(),
        resilience,
    })
    .unwrap()
    .backend;
    assert_eq!(
        backend.put_cas("claims/a", b"old".to_vec(), None).await.unwrap(),
        Cas::Ok
    );
    let etag = backend.get("claims/a").await.unwrap().1.unwrap();

    endpoint.lose_next_put_reply();
    assert_eq!(backend.delete_cas("claims/a", &etag).await.unwrap(), Cas::Ok);

    assert_eq!(backend.get("claims/a").await.unwrap().1, None);
    assert_eq!(
        backend.put_cas("claims/a", b"new".to_vec(), None).await.unwrap(),
        Cas::Ok
    );
    assert_eq!(backend.get("claims/a").await.unwrap().0, b"new");
}
