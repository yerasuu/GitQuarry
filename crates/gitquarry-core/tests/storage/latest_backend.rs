//! `AppContext::latest_backend`: past this process's read cache, and no more
//! downloads than that takes.

use gitquarry_core::app::AppContext;
use gitquarry_core::storage::{Backend, Cas};
use gitquarry_test_support::bucket_reads::{BucketCalls, Call};
use gitquarry_test_support::ctx;
use std::sync::Arc;

const KEY: &str = "some/object.json";

/// This process, behind a cache, and the bucket as every other one writes it.
fn server(dir: &std::path::Path) -> (AppContext, Arc<BucketCalls>) {
    let base = ctx(dir);
    let bucket = BucketCalls::over(Arc::clone(&base.backend));
    let cached = s3db::CachedBackend::new(bucket.clone(), s3db::CacheConfig::default());
    let server = AppContext {
        backend: Arc::new(cached),
        ..base
    };
    (server, bucket)
}

async fn put(backend: &dyn Backend, body: &str, etag: Option<&str>) -> Cas {
    backend.put_cas(KEY, body.into(), etag).await.unwrap()
}

async fn read(backend: &dyn Backend) -> (String, Option<String>) {
    let (body, etag) = backend.get(KEY).await.unwrap();
    (String::from_utf8(body).unwrap(), etag)
}

#[tokio::test]
async fn an_object_is_downloaded_once_and_once_more_after_writing_it() {
    let dir = tempfile::tempdir().unwrap();
    let (server, bucket) = server(dir.path());
    assert_eq!(put(server.backend().as_ref(), "one", None).await, Cas::Ok);
    bucket.take();
    let latest = server.latest_backend();
    let (get, put_call) = (Call::Get(KEY.to_string()), Call::Put(KEY.to_string()));

    let (body, etag) = read(latest.as_ref()).await;
    assert_eq!(body, "one");
    read(latest.as_ref()).await;
    assert_eq!(bucket.take(), std::slice::from_ref(&get));

    assert_eq!(put(latest.as_ref(), "two", etag.as_deref()).await, Cas::Ok);
    assert_eq!(read(latest.as_ref()).await.0, "two");
    // The cache's own download, which every write makes.
    assert_eq!(bucket.take(), [put_call, get]);
}

#[tokio::test]
async fn a_write_that_loses_to_another_process_is_followed_by_what_that_one_wrote() {
    let dir = tempfile::tempdir().unwrap();
    let (server, bucket) = server(dir.path());
    let latest = server.latest_backend();
    assert_eq!(put(latest.as_ref(), "ours", None).await, Cas::Ok);
    let (_, ours) = read(latest.as_ref()).await;
    assert_eq!(put(bucket.as_ref(), "theirs", ours.as_deref()).await, Cas::Ok);

    // A decision of its own never goes by what an earlier one wrote.
    assert_eq!(read(server.latest_backend().as_ref()).await.0, "theirs");
    assert_eq!(put(latest.as_ref(), "again", ours.as_deref()).await, Cas::Conflict);
    assert_eq!(read(latest.as_ref()).await.0, "theirs");
}
