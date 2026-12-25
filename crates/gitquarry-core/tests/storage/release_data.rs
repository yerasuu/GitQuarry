//! Two ways a release lost what it says to a bucket that misbehaved for a moment.

use gitquarry_core::config::BucketConfig;
use gitquarry_core::storage::remote::{ReleaseMeta, Remote};
use gitquarry_core::storage::{Cas, build_backend};
use gitquarry_test_support::fake_s3::FakeS3;
use gitquarry_test_support::{backend, cipher};
use s3db::BackendConfig;

fn release(notes: &str) -> ReleaseMeta {
    ReleaseMeta {
        tag: "v1".to_string(),
        notes: notes.to_string(),
        ..Default::default()
    }
}

/// Read as a release with nothing in it, the next edit would store just that.
#[tokio::test]
async fn a_release_truncated_to_nothing_is_an_error_and_not_an_empty_release() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = backend(dir.path());
    let remote = Remote::new(bucket.clone(), "repos/one".to_string(), cipher());
    assert_eq!(remote.put_release(&release("notes"), None).await.unwrap(), Cas::Ok);
    let stored = bucket.list_prefix("repos/one/releases/").await.unwrap();
    let key = &stored[0].0;
    let (_, etag) = bucket.get(key).await.unwrap();
    assert_eq!(bucket.put_cas(key, Vec::new(), etag.as_deref()).await.unwrap(), Cas::Ok);

    assert!(remote.get_release("v1").await.is_err());
}

/// Taken for a conflict, the caller would think that somebody else has the tag and
/// drop the files it just uploaded for a release that is there.
#[tokio::test]
async fn a_release_stored_with_its_answer_lost_is_not_a_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = FakeS3::start().await;
    let mut resilience = s3db::ResilienceConfig::default();
    resilience.local_dir = dir.path().to_path_buf();
    let bucket = build_backend(&BucketConfig {
        backend: BackendConfig::S3(endpoint.params()),
        passphrase: "passphrase".to_string().into(),
        resilience,
    })
    .unwrap()
    .backend;
    let remote = Remote::new(bucket, "repos/one".to_string(), cipher());

    endpoint.lose_next_put_reply();
    let created = remote.put_release(&release("notes"), None).await.unwrap();

    assert_eq!(created, Cas::Ok);
    let (stored, etag) = remote.get_release("v1").await.unwrap();
    assert_eq!(stored.notes, "notes");

    endpoint.lose_next_put_reply();
    let edited = remote.put_release(&release("edited"), etag.as_deref()).await.unwrap();

    assert_eq!(edited, Cas::Ok);
    assert_eq!(remote.get_release("v1").await.unwrap().0.notes, "edited");
}
