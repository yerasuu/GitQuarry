//! A bucket that can't be read is an error to whoever asks, never an empty
//! list or a missing peer: a sister lifts every ban a list leaves out, and an
//! admin or another instance would take "no bans" and "no peers" for fact.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::access;
use gitquarry_federation::domain::peer;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::sister;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_federation::web::router;
use gitquarry_test_support::{Page, federation_state, send};
use s3db::{Backend, Cas};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The bucket it wraps, whose listings fail once `listings_left` ran out.
#[derive(Debug)]
struct Unlistable {
    inner: Arc<dyn Backend>,
    listings_left: AtomicUsize,
}

#[async_trait::async_trait]
impl Backend for Unlistable {
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.listings_left
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1))
            .map_err(|_| anyhow::anyhow!("bucket unreadable (test)"))?;
        self.inner.list_prefix(prefix).await
    }
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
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
    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `state` over the same bucket, `listings` more of which will work.
fn unlistable(state: &FederationState, listings: usize) -> (Arc<FederationState>, Arc<Unlistable>) {
    let backend = Arc::new(Unlistable {
        inner: Arc::clone(&state.backend),
        listings_left: AtomicUsize::new(listings),
    });
    let state = Arc::new(FederationState {
        backend: Arc::clone(&backend) as Arc<dyn Backend>,
        peer_repos: Default::default(),
        ..state.clone()
    });
    (state, backend)
}

async fn link(state: &FederationState, name: &str, url: &str) {
    let peer = Peer {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

async fn request(state: &Arc<FederationState>, req: axum::http::request::Builder, body: &str) -> Page {
    let req = req
        .header("x-gitquarry-user", "alice")
        .header("x-gitquarry-user-uid", "alice-uid")
        .header("x-gitquarry-csrf", "csrf-from-core")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(&router(Arc::clone(state)), req).await
}

#[tokio::test]
async fn an_unreadable_peer_list_is_an_error_on_every_route_that_lists_it() {
    let dir = tempfile::tempdir().unwrap();
    let healthy = federation_state(dir.path(), "http://127.0.0.1:1");
    link(&healthy, "acme", "http://127.0.0.1:1").await;
    let (state, _) = unlistable(&healthy, 0);

    for path in [
        "/_api/instance",
        "/_api/banned-peers",
        "/_peers",
        "/_internal-out/peers",
        "/_internal-out/peer-repos",
    ] {
        let page = request(&state, Request::get(path), "").await;
        assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {}", page.body);
        assert!(!page.body.contains("bucket unreadable"), "{path}: {}", page.body);
    }
}

/// The bans can't be checked, so nothing is taken in.
#[tokio::test]
async fn an_announce_is_refused_while_the_bans_cannot_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _) = unlistable(&federation_state(dir.path(), "http://127.0.0.1:1"), 0);
    let url = "http://127.0.0.1:1";
    let body = serde_json::json!({"instance": {"name": "x", "web_base_url": url, "git_base_url": url}});

    let page = request(&state, Request::post("/_federation/gossip/announce"), &body.to_string()).await;

    assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{}", page.body);
    assert!(!page.body.contains("bucket unreadable"), "{}", page.body);
}

#[tokio::test]
async fn an_action_that_worked_says_so_when_the_list_after_it_fails() {
    let dir = tempfile::tempdir().unwrap();
    let healthy = federation_state(dir.path(), "http://127.0.0.1:1");
    link(&healthy, "acme", "http://127.0.0.1:1").await;
    let (state, _) = unlistable(&healthy, 0);

    let form = "csrf=csrf-from-core&action=set_access_level&name=acme&access_level=browse_only";
    let page = request(&state, Request::post("/_peers"), form).await;
    assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(page.body.contains("the change was saved"), "{}", page.body);

    let form = "csrf=csrf-from-core&action=set_access_level&name=acme&access_level=nonsense";
    let page = request(&state, Request::post("/_peers"), form).await;
    assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(page.body.contains("invalid access level"), "{}", page.body);
}

#[tokio::test]
async fn a_peer_whose_record_cannot_be_read_is_not_reported_missing() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let _ = state
        .backend
        .put_cas(".conf/peers/broken.json", b"not a sealed record".to_vec(), None)
        .await
        .unwrap();

    for path in ["/_internal-out/peer/broken", "/_internal-out/credential/broken"] {
        let page = request(&state, Request::get(path), "").await;
        assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {}", page.body);
    }
    let page = request(&state, Request::get("/_internal-out/peer/nobody"), "").await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
}

/// The caller's secret still checks out and only the ban list itself fails:
/// the answer that used to be `[]`.
#[tokio::test]
async fn a_failed_read_of_the_ban_list_never_makes_a_sister_lift_the_bans() {
    let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = federation_state(dir_a.path(), "http://127.0.0.1:1");
    let b = federation_state(dir_b.path(), "http://127.0.0.1:1");
    let (b_flaky, bucket) = unlistable(&b, usize::MAX);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b_url = format!("http://{}", listener.local_addr().unwrap());
    let app = router(b_flaky);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    link(&b, "spammer", "http://127.0.0.1:2").await;
    peer::ban(b.backend.as_ref(), &b.cipher, "spammer", "spam", "admin", AllowInsecure)
        .await
        .unwrap();
    let sister_of_a = Peer {
        name: "b".to_string(),
        web_base_url: b_url.clone(),
        git_base_url: b_url,
        ..Default::default()
    };
    let _ = access::put_peer(a.backend.as_ref(), &a.cipher, &sister_of_a, None)
        .await
        .unwrap();
    link(&b, "a", "http://127.0.0.1:1").await;
    for (state, name) in [(&a, "b"), (&b, "a")] {
        sister::request(state.backend.as_ref(), &state.cipher, name)
            .await
            .unwrap();
        sister::confirm_after_handshake(state.backend.as_ref(), &state.cipher, name, "shared")
            .await
            .unwrap();
    }
    let b_seen_by_a = access::get_peer(a.backend.as_ref(), &a.cipher, "b")
        .await
        .unwrap()
        .unwrap();
    let reconcile =
        || sister::reconcile_with_sister(a.backend.as_ref(), &a.cipher, &b_seen_by_a, "shared", AllowInsecure);
    let spammer_banned = || async {
        access::get_peer(a.backend.as_ref(), &a.cipher, "spammer")
            .await
            .unwrap()
            .is_some_and(|p| p.banned)
    };
    reconcile().await.unwrap();
    assert!(spammer_banned().await);

    // Checking the secret lists nothing; the ban list's own listing fails.
    // (The rate limit's overrides were cached by the round above.)
    bucket.listings_left.store(0, Ordering::SeqCst);
    assert!(reconcile().await.is_err());
    assert!(spammer_banned().await);

    // Nothing read before, the overrides included: an outage, not a bad credential.
    let page = send(
        &router(unlistable(&b, 0).0),
        Request::get("/_federation/sister/bans")
            .header("authorization", "Bearer shared")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn a_peer_repo_list_comes_back_soon_after_the_bucket_does() {
    let dir = tempfile::tempdir().unwrap();
    let (state, bucket) = unlistable(&federation_state(dir.path(), "http://127.0.0.1:1"), 0);
    let view = || request(&state, Request::get("/_internal-out/peer-repos"), "");
    assert_eq!(view().await.status, StatusCode::SERVICE_UNAVAILABLE);

    bucket.listings_left.store(usize::MAX, Ordering::SeqCst);
    // Held for a moment, so a burst of views doesn't queue on a dead bucket.
    assert_eq!(view().await.status, StatusCode::SERVICE_UNAVAILABLE);
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    assert_eq!(view().await.status, StatusCode::OK);
}
