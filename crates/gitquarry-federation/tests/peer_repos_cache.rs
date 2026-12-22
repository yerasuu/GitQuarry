//! What core's `/_internal-out/peer-repos`, asked on every anonymous index
//! and search view, costs this instance (FED-O-003, FED-O-015): repeated
//! views neither read the peer list again nor dial a peer again, a burst of
//! views on a cold cache dials each peer once, and a change to the peers
//! shows at the next view. Nor does a slow peer cost a visitor its slowness:
//! peers are dialed a few at a time, waited for briefly the first time only,
//! and fetched again behind the list they gave before.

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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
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

async fn peers_action(state: &Arc<FederationState>, form: &str) {
    let req = Request::post("/_peers")
        .header("x-gitquarry-user", "alice")
        .header("x-gitquarry-csrf", "csrf-from-core")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!("csrf=csrf-from-core&{form}")))
        .unwrap();
    assert_eq!(send(&router(Arc::clone(state)), req).await.status, StatusCode::OK);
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

    peers_action(&state, "action=ban_peer&name=acme&reason=spam").await;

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

/// Views until the answer contains `text`, for what a background fetch brings.
async fn view_until(state: &Arc<FederationState>, text: &str) {
    for _ in 0..100 {
        if view(state).await.contains(text) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("'{text}' never showed");
}

/// Long enough for a background fetch from a loopback peer to end.
const SETTLE: Duration = Duration::from_millis(300);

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
    tokio::time::sleep(SETTLE).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1, "dials right after a failure");

    advance(Duration::from_secs(6)).await;
    state.peer_repos.forget();
    view_until(&state, "acme/demo").await;
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_peer_that_keeps_failing_is_dialed_less_and_less() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (url, hits, _) = spawn_failing_peer().await;
    link(&state, "acme", &url).await;
    for dials in [1, 2, 2, 3] {
        state.peer_repos.forget();
        view(&state).await;
        tokio::time::sleep(SETTLE).await;
        assert_eq!(hits.load(Ordering::SeqCst), dials);
        advance(Duration::from_secs(6)).await;
    }
}

/// Moves the clock the cache goes by, without letting it run ahead on its
/// own while the test waits for the network.
async fn advance(by: Duration) {
    tokio::time::pause();
    tokio::time::advance(by).await;
    tokio::time::resume();
}

/// A peer whose list is `repo` as of now, answered after `delay`; both can
/// be changed.
struct Peerlike {
    url: String,
    now: Arc<Mutex<(&'static str, Duration)>>,
}

async fn spawn_changing_peer(repo: &'static str) -> Peerlike {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let now = Arc::new(Mutex::new((repo, Duration::ZERO)));
    let served = Arc::clone(&now);
    let app = axum::Router::new().route(
        "/_api/repos",
        axum::routing::get(move || {
            let (repo, delay) = *served.lock().unwrap();
            async move {
                tokio::time::sleep(delay).await;
                (
                    [("content-type", "application/json")],
                    format!(r#"[{{"name":"{repo}","description":null}}]"#),
                )
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Peerlike { url, now }
}

#[tokio::test]
async fn a_cold_cache_dials_a_few_peers_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (open, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (now_open, seen) = (Arc::clone(&open), Arc::clone(&most));
    let app = axum::Router::new().fallback(move || {
        let (open, most) = (Arc::clone(&now_open), Arc::clone(&seen));
        async move {
            most.fetch_max(open.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(100)).await;
            open.fetch_sub(1, Ordering::SeqCst);
            ([("content-type", "application/json")], "[]")
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for i in 0..40 {
        link(&state, &format!("peer{i}"), &format!("http://127.0.0.1:{port}")).await;
    }

    let page = view(&state).await;

    assert_eq!(page.matches("peer_name").count(), 40);
    let most = most.load(Ordering::SeqCst);
    assert!((2..=8).contains(&most), "{most} dials at once");
}

#[tokio::test]
async fn a_peer_that_hangs_holds_the_first_view_only_briefly() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (up, _) = spawn_peer(Duration::ZERO).await;
    let (hung, _) = spawn_peer(Duration::from_secs(60)).await;
    link(&state, "acme", &up).await;
    link(&state, "hung", &hung).await;

    let started = std::time::Instant::now();
    let page = view(&state).await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
    assert!(page.contains("acme/demo"), "{page}");
    assert!(page.contains("hung"), "{page}");

    // Still being asked, and not waited for again.
    state.peer_repos.forget();
    let started = std::time::Instant::now();
    view(&state).await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_list_that_ran_out_is_served_while_a_slow_peer_is_asked_again() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let peer = spawn_changing_peer("acme/old").await;
    link(&state, "acme", &peer.url).await;
    assert!(view(&state).await.contains("acme/old"));

    *peer.now.lock().unwrap() = ("acme/new", Duration::from_millis(1500));
    advance(Duration::from_secs(61)).await;
    let started = std::time::Instant::now();
    let page = view(&state).await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "took {:?}",
        started.elapsed()
    );
    assert!(page.contains("acme/old"), "{page}");

    tokio::time::sleep(Duration::from_millis(1500)).await;
    view_until(&state, "acme/new").await;
}

#[tokio::test]
async fn a_list_too_old_to_show_is_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let peer = spawn_changing_peer("acme/since-private").await;
    link(&state, "acme", &peer.url).await;
    view(&state).await;

    *peer.now.lock().unwrap() = ("acme/public", Duration::from_millis(200));
    advance(Duration::from_secs(301)).await;
    let page = view(&state).await;
    assert!(!page.contains("acme/since-private"), "{page}");
    assert!(page.contains("acme/public"), "{page}");
}

#[tokio::test]
async fn a_ban_made_while_a_view_waits_for_a_slow_peer_is_not_missed_by_it() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (up, hits) = spawn_peer(Duration::ZERO).await;
    let (hung, _) = spawn_peer(Duration::from_secs(60)).await;
    link(&state, "acme", &up).await;
    link(&state, "hung", &hung).await;

    let waiting = tokio::spawn({
        let state = Arc::clone(&state);
        async move { view(&state).await }
    });
    while hits.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    peers_action(&state, "action=ban_peer&name=acme&reason=spam").await;

    let page = waiting.await.unwrap();
    assert!(!page.contains("acme"), "{page}");
}

/// Seen through a second link to the same address, which must start over: a
/// kept list would be shown for it without asking.
#[tokio::test]
async fn an_unlinked_peers_list_is_not_kept() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (url, hits) = spawn_peer(Duration::ZERO).await;
    link(&state, "acme", &url).await;
    assert!(view(&state).await.contains("acme/demo"));

    peers_action(&state, "action=delete_peer&name=acme").await;
    assert_eq!(view(&state).await, "[]");
    link(&state, "acme", &url).await;
    state.peer_repos.forget();

    assert!(view(&state).await.contains("acme/demo"));
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}
