//! What a caller already past the public ceiling still costs in storage
//! reads (FED-P-007): the rate limit runs before every public route, so
//! whatever it reads per request is the price of a flood, blocked or not.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_federation::access;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use s3db::{Backend, Cas};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Counts every read (object or listing) that reaches the bucket.
#[derive(Debug)]
struct CountingBackend {
    inner: Arc<dyn Backend>,
    reads: AtomicUsize,
}

impl CountingBackend {
    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl Backend for CountingBackend {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.inner.put_cas(key, body, expected_etag).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }
    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.list_prefix(prefix).await
    }
    async fn put_stream(&self, key: &str, source: &std::path::Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &std::path::Path) -> anyhow::Result<()> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_stream(key, dest).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_range(key, offset, len).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A public ceiling of 1, the override heuristic on, and 20 linked peers.
async fn flooded_state(root: &std::path::Path) -> (Arc<FederationState>, Arc<CountingBackend>) {
    let base = federation_state(root, "http://127.0.0.1:1");
    for i in 0..20 {
        let peer = Peer {
            name: format!("peer{i}"),
            web_base_url: format!("https://peer{i}.example"),
            git_base_url: format!("https://peer{i}.example"),
            ..Default::default()
        };
        access::put_peer(base.backend.as_ref(), &base.cipher, &peer, None)
            .await
            .unwrap();
    }
    let counting = Arc::new(CountingBackend {
        inner: Arc::clone(&base.backend),
        reads: AtomicUsize::new(0),
    });
    let state = Arc::new(FederationState {
        backend: Arc::clone(&counting) as Arc<dyn Backend>,
        rate_limit_public_max: 1,
        rate_limit_peer_override_by_ip: true,
        ..Arc::unwrap_or_clone(base)
    });
    (state, counting)
}

async fn status(state: &Arc<FederationState>, bearer: Option<&str>) -> StatusCode {
    let mut req = Request::get("/_api/banned-peers").header("x-forwarded-for", "198.51.100.7");
    if let Some(bearer) = bearer {
        req = req.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    }
    send(&router(Arc::clone(state)), req.body(Body::empty()).unwrap())
        .await
        .status
}

#[tokio::test]
async fn a_caller_past_the_ceiling_costs_no_peer_reads() {
    let dir = tempfile::tempdir().unwrap();
    let (state, counting) = flooded_state(dir.path()).await;
    assert_ne!(status(&state, None).await, StatusCode::TOO_MANY_REQUESTS);

    let before = counting.reads();
    for _ in 0..50 {
        assert_eq!(status(&state, None).await, StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(counting.reads() - before, 0, "storage reads for 50 refused requests");
}

#[tokio::test]
async fn made_up_bearer_tokens_stop_being_looked_up_past_the_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let (state, counting) = flooded_state(dir.path()).await;
    assert_ne!(
        status(&state, Some("token_made_up_0")).await,
        StatusCode::TOO_MANY_REQUESTS
    );

    let before = counting.reads();
    for i in 1..=50 {
        let bearer = format!("token_made_up_{i}");
        assert_eq!(status(&state, Some(&bearer)).await, StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(counting.reads() - before, 0, "storage reads for 50 refused requests");
}
