//! What `open_bucket` adds to the engine's own drivers.

use gitquarry_config::open_bucket;
use gitquarry_test_support::fake_s3::FakeS3;
use s3db::{Backend, BackendConfig, Cas, LocalEngine, LocalParams};
use std::sync::Arc;

/// What s3db takes for no object since 0.8.0. It is stored, so it can't change.
const MARKER: &[u8] = b"s3db deleted object\n";

/// Over an endpoint that deletes whatever `If-Match` says.
async fn remote() -> (FakeS3, Arc<dyn Backend>) {
    let endpoint = FakeS3::start().await;
    let backend = open_bucket(&BackendConfig::S3(endpoint.params())).unwrap();
    (endpoint, backend)
}

async fn stored(backend: &dyn Backend, key: &str) -> String {
    assert_eq!(backend.put_cas(key, b"a claim".to_vec(), None).await.unwrap(), Cas::Ok);
    backend.get(key).await.unwrap().1.unwrap()
}

/// Straight on the driver, which is how claims, versions and groups are removed.
#[tokio::test]
async fn without_conditional_deletes_only_the_version_that_was_read_is_deleted() {
    let (endpoint, backend) = remote().await;
    let read = stored(backend.as_ref(), "claims/a").await;
    let written_since = backend.put_cas("claims/a", b"newer".to_vec(), Some(&read)).await;
    assert_eq!(written_since.unwrap(), Cas::Ok);

    assert_eq!(backend.delete_cas("claims/a", &read).await.unwrap(), Cas::Conflict);
    let (body, current) = backend.get("claims/a").await.unwrap();
    assert_eq!(body, b"newer");

    let current = current.unwrap();
    assert_eq!(backend.delete_cas("claims/a", &current).await.unwrap(), Cas::Ok);
    assert_eq!(endpoint.stored("claims/a").as_deref(), Some(MARKER));
    assert_eq!(backend.delete_cas("claims/a", &current).await.unwrap(), Cas::Conflict);
}

#[tokio::test]
async fn what_was_deleted_without_conditional_deletes_is_gone_for_every_reader() {
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, backend) = remote().await;
    let etag = stored(backend.as_ref(), "claims/a").await;
    let _ = stored(backend.as_ref(), "claims/b").await;
    assert_eq!(backend.delete_cas("claims/a", &etag).await.unwrap(), Cas::Ok);

    // Another process, and the engine's own driver.
    let other = open_bucket(&BackendConfig::S3(endpoint.params())).unwrap();
    let bare = s3db::build_backend(&BackendConfig::S3(endpoint.params())).unwrap();
    for reader in [backend, other, bare] {
        assert_eq!(reader.get("claims/a").await.unwrap(), (Vec::new(), None));
        assert_eq!(reader.get_uncached("claims/a").await.unwrap(), (Vec::new(), None));
        for len in [0, 5] {
            assert!(reader.get_range("claims/a", 0, len).await.is_err());
        }
        assert!(reader.get_stream("claims/a", &dir.path().join("a")).await.is_err());
        let listed = reader.list_prefix("claims/").await.unwrap();
        assert_eq!(listed, [("claims/b".to_string(), 7)]);
        let page = reader.list_page("claims/", None, 10).await.unwrap();
        assert_eq!(page.entries, listed);
    }
}

#[tokio::test]
async fn a_key_deleted_without_conditional_deletes_can_be_created_again_once() {
    let (endpoint, backend) = remote().await;
    let old = stored(backend.as_ref(), "claims/a").await;
    assert_eq!(backend.delete_cas("claims/a", &old).await.unwrap(), Cas::Ok);
    let overwritten = backend.put_cas("claims/a", b"late".to_vec(), Some(&old)).await;
    assert_eq!(overwritten.unwrap(), Cas::Conflict);

    let new = stored(backend.as_ref(), "claims/a").await;

    let second = backend.put_cas("claims/a", b"second".to_vec(), None).await;
    assert_eq!(second.unwrap(), Cas::Conflict);
    assert_eq!(backend.delete_cas("claims/a", &old).await.unwrap(), Cas::Conflict);
    assert_eq!(backend.get("claims/a").await.unwrap(), (b"a claim".to_vec(), Some(new)));

    // A plain delete leaves nothing at all.
    let _ = backend.delete("claims/a").await.unwrap();
    assert_eq!(endpoint.stored("claims/a"), None);
}

/// s3db takes the refusal as the sign to delete these its own way, and nothing is
/// created at their keys again to take a marker away.
#[tokio::test]
async fn no_marker_is_left_at_the_records_of_s3db() {
    let (endpoint, backend) = remote().await;
    for key in [
        ".conf/tokens/.deleted/a",
        ".conf/tokens/.expiry/00/a",
        ".conf/tokens/.expiry-at/00/a",
        ".conf/tokens/.history/a/1",
    ] {
        let etag = stored(backend.as_ref(), key).await;
        assert!(backend.delete_cas(key, &etag).await.is_err(), "{key}");
        assert_eq!(endpoint.stored(key).as_deref(), Some(&b"a claim"[..]), "{key}");
    }
}

/// In `If-Match`, `*` is met by whatever is stored and a list by any of its etags.
#[tokio::test]
async fn an_etag_that_names_no_single_version_writes_and_deletes_nothing() {
    let (endpoint, backend) = remote().await;
    let etag = stored(backend.as_ref(), "claims/a").await;
    for expected in ["*", "", "\"*\"", &format!("\"other\", {etag}")] {
        let written = backend.put_cas("claims/a", b"mine".to_vec(), Some(expected)).await;
        assert!(written.is_err(), "{expected}");
        assert!(backend.delete_cas("claims/a", expected).await.is_err(), "{expected}");
    }
    assert_eq!(endpoint.stored("claims/a").as_deref(), Some(&b"a claim"[..]));
}

/// A backup destination whose credentials may only add.
#[tokio::test]
async fn credentials_that_cant_delete_still_write_and_leave_markers() {
    let (endpoint, backend) = remote().await;
    endpoint.refuse_deletes();
    let etag = stored(backend.as_ref(), "claims/a").await;
    assert_eq!(backend.delete_cas("claims/a", &etag).await.unwrap(), Cas::Ok);
    assert_eq!(endpoint.stored("claims/a").as_deref(), Some(MARKER));
}

#[tokio::test]
async fn an_endpoint_that_ignores_conditional_writes_can_only_be_read() {
    let (endpoint, backend) = remote().await;
    let _ = stored(backend.as_ref(), "claims/a").await;
    endpoint.ignore_put_conditions();

    let other = open_bucket(&BackendConfig::S3(endpoint.params())).unwrap();
    let refused = other.put_cas("claims/a", b"mine".to_vec(), None).await.unwrap_err();
    assert!(
        format!("{refused:#}").contains("doesn't honour conditional writes"),
        "{refused:#}"
    );
    assert_eq!(other.get("claims/a").await.unwrap().0, b"a claim");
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

/// `s3db` lists `.history/` to purge the copies of a deleted secret: one that isn't
/// listed would stay in the bucket.
#[tokio::test]
async fn the_files_engine_lists_what_is_below_an_empty_segment() {
    let dir = tempfile::tempdir().unwrap();
    #[allow(deprecated)]
    let engine = LocalEngine::Files;
    let params = LocalParams::new(dir.path().to_string_lossy(), engine);
    let backend = open_bucket(&BackendConfig::Local(params)).unwrap();
    let archived = ["1", "2", "3"].map(|version| format!("tokens//.history/peer/{version}.json"));
    for key in archived.iter().map(String::as_str).chain(["tokens//peer.json"]) {
        let _ = stored(backend.as_ref(), key).await;
    }

    for prefix in ["tokens//.history/", "tokens//.history/peer/", "tokens//.his"] {
        let listed = backend.list_prefix(prefix).await.unwrap();
        assert_eq!(listed, archived.clone().map(|key| (key, 7)), "{prefix}");
        let mut paged = Vec::new();
        let mut after = None;
        loop {
            let page = backend.list_page(prefix, after.as_deref(), 1).await.unwrap();
            paged.extend(page.entries);
            let Some(next) = page.next_after else { break };
            after = Some(next);
        }
        assert_eq!(paged, listed, "{prefix}");
    }
    let before = backend.list_page("tokens//.history/", Some("tokens"), 9).await.unwrap();
    assert_eq!(before.entries.len(), 3);
    let past = backend.list_page("tokens//.history/", Some("u"), 9).await.unwrap();
    assert!(past.entries.is_empty());
    // Not everything under `tokens/`.
    assert!(backend.list_prefix("tokens//").await.unwrap().is_empty());
}
