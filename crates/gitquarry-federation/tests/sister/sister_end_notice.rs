//! What ending a sister relationship means on the other side: it is told, by
//! a call that only the holder of the shared secret can make, and nothing
//! that instance answers, or doesn't, gets in the way of the ending here.

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, Uri};
use gitquarry_federation::entities::Peer;
use gitquarry_federation::sister::{BanAction, BanEventWire};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web::router;
use gitquarry_federation::{access, sister};
use gitquarry_test_support::{federation_state, send};
use std::path::Path;
use std::sync::{Arc, Mutex};

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn spawn_instance(root: &Path) -> (Arc<FederationState>, String) {
    let state = federation_state(root, "http://127.0.0.1:1");
    let url = serve(router(Arc::clone(&state))).await;
    (state, url)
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

async fn make_sister(state: &FederationState, name: &str, url: &str) {
    link(state, name, url).await;
    sister::request(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap();
    sister::confirm_after_handshake(state.backend.as_ref(), &state.cipher, name, "shared")
        .await
        .unwrap();
}

async fn get(state: &FederationState, name: &str) -> Option<Peer> {
    access::get_peer(state.backend.as_ref(), &state.cipher, name)
        .await
        .unwrap()
}

async fn sister_bans(state: &FederationState, sister_name: &str, peer_name: &str) {
    let event = BanEventWire {
        peer_name: peer_name.to_string(),
        git_base_url: format!("https://{peer_name}.example"),
        web_base_url: None,
        action: BanAction::Ban,
        reason: Some("abuse".to_string()),
        banned_by: "bob".to_string(),
        banned_at: None,
    };
    sister::apply_ban_event(state.backend.as_ref(), &state.cipher, sister_name, &event)
        .await
        .unwrap();
}

async fn peers_action(state: &Arc<FederationState>, action: &str, name: &str) {
    let req = Request::post("/_peers")
        .header("x-gitquarry-user", "alice")
        .header("x-gitquarry-csrf", "csrf-from-core")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "csrf=csrf-from-core&action={action}&name={name}&reason=abuse"
        )))
        .unwrap();
    assert_eq!(send(&router(Arc::clone(state)), req).await.status, StatusCode::OK);
}

async fn send_end(state: &Arc<FederationState>, secret: Option<&str>) -> StatusCode {
    let mut req = Request::post("/_federation/sister/end");
    if let Some(secret) = secret {
        req = req.header("authorization", format!("Bearer {secret}"));
    }
    send(&router(Arc::clone(state)), req.body(Body::empty()).unwrap())
        .await
        .status
}

/// A peer that notes the calls it gets and answers each with `status`.
async fn spawn_recorder(status: StatusCode) -> (String, Arc<Mutex<Vec<String>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&calls);
    let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let bearer = headers
            .get("authorization")
            .map_or("none", |v| v.to_str().unwrap())
            .to_string();
        seen.lock().unwrap().push(format!("{} {bearer}", uri.path()));
        async move { status }
    });
    (serve(app).await, calls)
}

#[tokio::test]
async fn ending_or_deleting_a_sister_ends_it_on_the_other_side_too() {
    for action in ["end_sister", "delete_peer"] {
        let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, a_url) = spawn_instance(dir_a.path()).await;
        let (b, b_url) = spawn_instance(dir_b.path()).await;
        make_sister(&a, "b", &b_url).await;
        make_sister(&b, "a", &a_url).await;
        link(&b, "acme", "http://127.0.0.1:1").await;
        sister_bans(&b, "a", "acme").await;
        sister_bans(&b, "a", "stranger").await;

        peers_action(&a, action, "b").await;

        let left = get(&b, "a").await.expect("still linked");
        assert!(
            !left.sister_confirmed && !left.sister_requested && !left.banned,
            "{action}"
        );
        assert!(!get(&b, "acme").await.unwrap().banned, "{action}");
        assert!(get(&b, "stranger").await.is_none(), "{action}");
        assert_eq!(send_end(&b, Some("shared")).await, StatusCode::UNAUTHORIZED, "{action}");
    }
}

#[tokio::test]
async fn only_the_holder_of_the_secret_ends_only_its_own_relationship() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    make_sister(&state, "sis", "http://127.0.0.1:1").await;
    link(&state, "waiting", "http://127.0.0.1:1").await;
    let staged = sister::request(state.backend.as_ref(), &state.cipher, "waiting")
        .await
        .unwrap();
    sister_bans(&state, "sis", "acme").await;

    for secret in [None, Some(""), Some("guess"), Some(staged.as_str())] {
        assert_eq!(send_end(&state, secret).await, StatusCode::UNAUTHORIZED, "{secret:?}");
    }

    assert!(get(&state, "sis").await.unwrap().sister_confirmed);
    assert!(get(&state, "waiting").await.unwrap().sister_requested);
    assert!(get(&state, "acme").await.unwrap().banned);

    assert_eq!(send_end(&state, Some("shared")).await, StatusCode::OK);
    assert!(!get(&state, "sis").await.unwrap().sister_confirmed);
    assert!(get(&state, "waiting").await.unwrap().sister_requested);
    assert!(get(&state, "acme").await.is_none());
}

/// A ban is this side's decision, which the banned one can't touch.
#[tokio::test]
async fn a_banned_sister_can_neither_end_it_nor_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (url, calls) = spawn_recorder(StatusCode::OK).await;
    make_sister(&state, "sis", &url).await;
    peers_action(&state, "ban_peer", "sis").await;

    assert_eq!(send_end(&state, Some("shared")).await, StatusCode::UNAUTHORIZED);
    let sis = get(&state, "sis").await.unwrap();
    assert!(sis.banned && sis.sister_confirmed);

    peers_action(&state, "end_sister", "sis").await;
    assert!(!get(&state, "sis").await.unwrap().sister_confirmed);
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_peer_that_refuses_the_notice_or_is_gone_does_not_stop_the_ending() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    // What a version without the route answers.
    let (old, calls) = spawn_recorder(StatusCode::NOT_FOUND).await;
    make_sister(&state, "old", &old).await;
    make_sister(&state, "gone", "http://127.0.0.1:1").await;
    link(&state, "plain", &old).await;

    for name in ["old", "gone", "plain"] {
        peers_action(&state, "end_sister", name).await;
        assert!(!get(&state, name).await.unwrap().sister_confirmed, "{name}");
    }
    peers_action(&state, "delete_peer", "old").await;

    assert!(get(&state, "old").await.is_none());
    assert_eq!(*calls.lock().unwrap(), ["/_federation/sister/end Bearer shared"]);
}
