//! Banning a sister cuts it off both ways: it is called no more, its secret
//! opens nothing here, and what it sends or lists is not applied.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::domain::peer;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::sister::{self, BanAction, BanEventWire};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport::AllowInsecure;
use gitquarry_federation::web::router;
use gitquarry_federation::{access, instance_client};
use gitquarry_test_support::{federation_state, send};
use gitquarry_wire::shutdown::ModuleShutdown;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const SECRET: &str = "shared-secret";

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

async fn make_sister(state: &FederationState, name: &str, url: &str) {
    link(state, name, url).await;
    sister::request(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap();
    sister::confirm_after_handshake(state.backend.as_ref(), &state.cipher, name, SECRET)
        .await
        .unwrap();
}

async fn ban(state: &FederationState, name: &str) {
    assert!(
        peer::ban(
            state.backend.as_ref(),
            &state.cipher,
            name,
            "abuse",
            "admin",
            AllowInsecure
        )
        .await
        .unwrap()
    );
}

async fn is_banned(state: &FederationState, name: &str) -> bool {
    access::get_peer(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap()
        .is_some_and(|p| p.banned)
}

/// A sister that lists a ban of `victim` and counts every call it gets,
/// each answered after `delay`.
async fn spawn_sister(delay: Duration) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let app = axum::Router::new().fallback(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        async move {
            tokio::time::sleep(delay).await;
            (
                [("content-type", "application/json")],
                r#"[{"peer_name":"victim","git_base_url":"https://victim.example","ban_reason":"x","banned_by":"m","banned_at":null}]"#,
            )
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, hits)
}

#[tokio::test]
async fn a_banned_sisters_secret_opens_nothing_and_its_events_are_not_applied() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    make_sister(&state, "sis", "http://127.0.0.1:1").await;
    link(&state, "victim", "https://victim.example").await;
    ban(&state, "sis").await;

    let list = Request::get("/_federation/sister/bans")
        .header("authorization", format!("Bearer {SECRET}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        send(&router(Arc::clone(&state)), list).await.status,
        StatusCode::UNAUTHORIZED
    );

    let event = BanEventWire {
        peer_name: "victim".to_string(),
        git_base_url: "https://victim.example".to_string(),
        web_base_url: None,
        action: BanAction::Ban,
        reason: Some("x".to_string()),
        banned_by: "m".to_string(),
        banned_at: None,
    };
    let push = Request::post("/_federation/sister/ban-event")
        .header("authorization", format!("Bearer {SECRET}"))
        .body(Body::from(serde_json::to_vec(&event).unwrap()))
        .unwrap();
    assert_eq!(
        send(&router(Arc::clone(&state)), push).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert!(!is_banned(&state, "victim").await);
}

#[tokio::test]
async fn a_banned_sister_is_neither_pushed_to_nor_reconciled_with() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (url, hits) = spawn_sister(Duration::ZERO).await;
    make_sister(&state, "sis", &url).await;
    link(&state, "victim", "https://victim.example").await;
    link(&state, "other", "https://other.example").await;

    // Its own ban is not announced to it either.
    ban(&state, "sis").await;
    ban(&state, "other").await;

    let shutdown = ModuleShutdown::default();
    let tick = tokio::spawn(sister::run_periodic_reconcile_tick(
        shutdown.clone(),
        Arc::clone(&state.backend),
        Arc::clone(&state.cipher),
        1,
        AllowInsecure,
    ));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    shutdown.begin_drain();
    tick.await.unwrap();

    assert_eq!(hits.load(Ordering::SeqCst), 0, "calls to a banned sister");
    assert!(!is_banned(&state, "victim").await);
}

#[tokio::test]
async fn a_sister_banned_while_its_list_is_on_the_way_does_not_get_it_applied() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (url, hits) = spawn_sister(Duration::from_millis(500)).await;
    make_sister(&state, "sis", &url).await;
    link(&state, "victim", "https://victim.example").await;
    let sis = access::get_peer(state.backend.as_ref(), &state.cipher, "sis")
        .await
        .unwrap()
        .unwrap();

    let round = tokio::spawn({
        let state = Arc::clone(&state);
        async move {
            sister::reconcile_with_sister(state.backend.as_ref(), &state.cipher, &sis, SECRET, AllowInsecure).await
        }
    });
    while hits.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Written directly: `peer::ban` itself would wait on the slow sister
    // wherever it still pushes to it, and land after the list did.
    let (stored, etag) = Peer::get(state.backend.as_ref(), &state.cipher, "sis").await.unwrap();
    let mut stored = stored.unwrap();
    stored.banned = true;
    stored
        .put(state.backend.as_ref(), &state.cipher, etag.as_deref())
        .await
        .unwrap();

    round.await.unwrap().unwrap();
    assert!(!is_banned(&state, "victim").await);
}

#[tokio::test]
async fn a_banned_peer_cannot_become_a_sister() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    link(&state, "acme", "http://127.0.0.1:1").await;
    let staged = sister::request(state.backend.as_ref(), &state.cipher, "acme")
        .await
        .unwrap();
    ban(&state, "acme").await;

    assert!(
        !sister::verify_staged_secret(state.backend.as_ref(), &state.cipher, "acme", &staged)
            .await
            .unwrap()
    );
    // `Ok(false)` rather than a failed dial-back: it isn't called at all.
    assert!(
        !sister::receive_handshake(
            state.backend.as_ref(),
            &state.cipher,
            "me",
            "acme",
            "offered",
            AllowInsecure
        )
        .await
        .unwrap()
    );
    assert!(
        sister::confirm_after_handshake(state.backend.as_ref(), &state.cipher, "acme", &staged)
            .await
            .is_err()
    );
    assert!(
        sister::request(state.backend.as_ref(), &state.cipher, "acme")
            .await
            .is_err()
    );
}

/// The ban suspends the relationship, it doesn't end it: lifting it brings
/// the sync back without a new handshake.
#[tokio::test]
async fn unbanning_a_sister_resumes_the_sync() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    make_sister(&state, "sis", "http://127.0.0.1:1").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = router(Arc::clone(&state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    ban(&state, "sis").await;
    assert!(
        instance_client::fetch_sister_bans(&url, SECRET, AllowInsecure)
            .await
            .is_err()
    );
    assert!(
        peer::unban(state.backend.as_ref(), &state.cipher, "sis", AllowInsecure)
            .await
            .unwrap()
    );
    assert!(
        instance_client::fetch_sister_bans(&url, SECRET, AllowInsecure)
            .await
            .unwrap()
            .is_empty()
    );
}
