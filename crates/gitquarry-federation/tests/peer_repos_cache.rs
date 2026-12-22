//! What core's `/_internal-out/peer-repos`, asked on every anonymous index
//! and search view, costs this instance (FED-O-003, FED-O-015): repeated
//! views neither read the peer list again nor dial a peer again, a burst of
//! views on a cold cache dials each peer once, and a change to the peers
//! shows at the next view.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::CountingBackend;
use gitquarry_federation::access;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::sister;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use s3db::Backend;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

/// A peer answering `/_api/repos` with one repo after `delay`, counting the hits.
async fn spawn_peer(delay: Duration) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let app = axum::Router::new().route(
        "/_api/repos",
        axum::routing::get(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async move {
                tokio::time::sleep(delay).await;
                (
                    [("content-type", "application/json")],
                    r#"[{"name":"acme/demo","description":null}]"#,
                )
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, hits)
}

async fn link(state: &FederationState, name: &str, url: &str) {
    let peer = Peer {
        name: name.to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        ..Default::default()
    };
    access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
}

async fn view(state: &Arc<FederationState>) -> String {
    let req = Request::get("/_internal-out/peer-repos").body(Body::empty()).unwrap();
    let page = send(&router(Arc::clone(state)), req).await;
    assert_eq!(page.status, StatusCode::OK);
    page.body
}

#[tokio::test]
async fn repeated_views_do_not_read_the_peers_again() {
    let dir = tempfile::tempdir().unwrap();
    let base = federation_state(dir.path(), "http://127.0.0.1:1");
    let (url, _) = spawn_peer(Duration::ZERO).await;
    link(&base, "acme", &url).await;
    let counting = CountingBackend::new(Arc::clone(&base.backend));
    let state = Arc::new(FederationState {
        backend: Arc::clone(&counting) as Arc<dyn Backend>,
        ..Arc::unwrap_or_clone(base)
    });
    assert!(view(&state).await.contains("acme/demo"));

    let before = counting.reads();
    for _ in 0..20 {
        assert!(view(&state).await.contains("acme/demo"));
    }
    assert_eq!(counting.reads() - before, 0, "storage reads for 20 views");
}

#[tokio::test]
async fn a_burst_of_views_on_a_cold_cache_dials_each_peer_once() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (url, hits) = spawn_peer(Duration::from_millis(500)).await;
    link(&state, "acme", &url).await;

    let mut views = tokio::task::JoinSet::new();
    for _ in 0..20 {
        let state = Arc::clone(&state);
        views.spawn(async move { view(&state).await });
    }
    while let Some(body) = views.join_next().await {
        assert!(body.unwrap().contains("acme/demo"));
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_ban_on_the_peers_page_shows_at_the_next_view() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (url, _) = spawn_peer(Duration::ZERO).await;
    link(&state, "acme", &url).await;
    assert!(view(&state).await.contains("acme/demo"));

    let req = Request::post("/_peers")
        .header("x-gitquarry-user", "alice")
        .header("x-gitquarry-csrf", "csrf-from-core")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("csrf=csrf-from-core&action=ban_peer&name=acme&reason=spam"))
        .unwrap();
    assert_eq!(send(&router(Arc::clone(&state)), req).await.status, StatusCode::OK);

    assert!(!view(&state).await.contains("acme/demo"));
}

#[tokio::test]
async fn a_sisters_ban_shows_at_the_next_view() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (url, _) = spawn_peer(Duration::ZERO).await;
    link(&state, "acme", &url).await;
    link(&state, "sis", "https://sis.example").await;
    sister::request(state.backend.as_ref(), &state.cipher, "sis")
        .await
        .unwrap();
    sister::confirm_after_handshake(state.backend.as_ref(), &state.cipher, "sis", "shared-secret")
        .await
        .unwrap();
    assert!(view(&state).await.contains("acme/demo"));

    let event = serde_json::json!({
        "peer_name": "acme", "git_base_url": url,
        "action": "ban", "reason": "abuse", "banned_by": "bob", "banned_at": null
    });
    let req = Request::post("/_federation/sister/ban-event")
        .header("authorization", "Bearer shared-secret")
        .body(Body::from(serde_json::to_vec(&event).unwrap()))
        .unwrap();
    assert_eq!(send(&router(Arc::clone(&state)), req).await.status, StatusCode::OK);

    assert!(!view(&state).await.contains("acme/demo"));
}

/// A peer that answers `/_api/repos` with a 500 until told to recover,
/// counting the hits.
async fn spawn_failing_peer() -> (String, Arc<AtomicUsize>, Arc<AtomicBool>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (hits, up) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
    let (counter, healthy) = (Arc::clone(&hits), Arc::clone(&up));
    let app = axum::Router::new().route(
        "/_api/repos",
        axum::routing::get(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            let status = match healthy.load(Ordering::SeqCst) {
                true => StatusCode::OK,
                false => StatusCode::INTERNAL_SERVER_ERROR,
            };
            async move {
                (
                    status,
                    [("content-type", "application/json")],
                    r#"[{"name":"acme/demo","description":null}]"#,
                )
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, hits, up)
}

/// `forget` drops the whole answer before each view, so only what is
/// remembered of the peer itself decides whether it is dialed.
#[tokio::test]
async fn a_peer_that_failed_once_is_back_soon_after_it_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (url, hits, up) = spawn_failing_peer().await;
    link(&state, "acme", &url).await;
    assert!(!view(&state).await.contains("acme/demo"));
    up.store(true, Ordering::SeqCst);

    for _ in 0..20 {
        state.peer_repos.forget();
        view(&state).await;
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1, "dials right after a failure");

    tokio::time::sleep(Duration::from_millis(5100)).await;
    state.peer_repos.forget();
    assert!(view(&state).await.contains("acme/demo"));
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_peer_that_keeps_failing_is_dialed_less_and_less() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (url, hits, _) = spawn_failing_peer().await;
    link(&state, "acme", &url).await;
    for dials in [1, 2, 2] {
        state.peer_repos.forget();
        view(&state).await;
        assert_eq!(hits.load(Ordering::SeqCst), dials);
        tokio::time::sleep(Duration::from_millis(5100)).await;
    }
    state.peer_repos.forget();
    view(&state).await;
    assert_eq!(hits.load(Ordering::SeqCst), 3);
}
