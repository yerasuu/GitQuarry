use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::access;
use gitquarry_federation::domain::peer_credential;
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use gitquarry_wire::Uid;
use std::sync::Arc;

/// The comment form as core proxies it, with the session uid core forwards
/// when there is one.
async fn post_comment(state: &Arc<FederationState>, uid: Option<&Uid>) -> StatusCode {
    let mut req = Request::post("/_remote_pulls/comment").header("content-type", "application/json");
    if let Some(uid) = uid {
        req = req.header("x-gitquarry-user-uid", uid.to_string());
    }
    let body = serde_json::json!({"peer": "acme", "repo": "acme/demo", "number": 1, "body": "hi"});
    let req = req.body(Body::from(serde_json::to_vec(&body).unwrap())).unwrap();
    send(&router(Arc::clone(state)), req).await.status
}

#[tokio::test]
async fn rejects_without_the_forwarded_uid_header() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    assert_eq!(post_comment(&state, None).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn rejects_a_peer_thats_not_full_access_level() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: "https://acme.example".to_string(),
        git_base_url: "https://acme.example".to_string(),
        linked_at: String::new(),
        access_level: PeerAccessLevel::BrowseAndFork,
        banned: false,
        ban_reason: None,
        banned_at: None,
        banned_by: String::new(),
        ..Default::default()
    };
    access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();

    let uid = Uid::new();
    assert_eq!(post_comment(&state, Some(&uid)).await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn rejects_without_a_linked_credential() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: "https://acme.example".to_string(),
        git_base_url: "https://acme.example".to_string(),
        linked_at: String::new(),
        access_level: PeerAccessLevel::Full,
        banned: false,
        ban_reason: None,
        banned_at: None,
        banned_by: String::new(),
        ..Default::default()
    };
    access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();

    let uid = Uid::new();
    assert_eq!(post_comment(&state, Some(&uid)).await, StatusCode::FORBIDDEN);
}

/// "No such peer" and "no credential" would send the user off to link again
/// what is already there.
#[tokio::test]
async fn a_peer_or_credential_that_cannot_be_read_is_an_outage() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: "https://acme.example".to_string(),
        git_base_url: "https://acme.example".to_string(),
        access_level: PeerAccessLevel::Full,
        ..Default::default()
    };
    access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
    let uid = Uid::new();
    for key in [
        format!(".conf/peer-tokens/{uid}/acme.json"),
        ".conf/peers/acme.json".to_string(),
    ] {
        let (_, etag) = state.backend.get(&key).await.unwrap();
        state
            .backend
            .put_cas(&key, b"not a sealed record".to_vec(), etag.as_deref())
            .await
            .unwrap();
        assert_eq!(
            post_comment(&state, Some(&uid)).await,
            StatusCode::SERVICE_UNAVAILABLE,
            "{key}"
        );
    }
}

/// The notice for a comment that the peer at `url` gets with a linked
/// credential, for a viewer whose language core says is `locale`.
async fn comment_notice(state: &Arc<FederationState>, url: &str, locale: &str) -> String {
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        access_level: PeerAccessLevel::Full,
        ..Default::default()
    };
    let (_, etag) = Peer::get(state.backend.as_ref(), &state.cipher, "acme").await.unwrap();
    access::put_peer(state.backend.as_ref(), &state.cipher, &peer, etag.as_deref())
        .await
        .unwrap();
    let uid = Uid::new();
    peer_credential::set(state.backend.as_ref(), &state.cipher, &uid, "acme", "token_secret", "")
        .await
        .unwrap();
    let body = serde_json::json!({"peer": "acme", "repo": "acme/demo", "number": 1, "body": "hi"});
    let req = Request::post("/_remote_pulls/comment")
        .header("content-type", "application/json")
        .header("x-gitquarry-user-uid", uid.to_string())
        .header("x-gitquarry-locale", locale)
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let page = send(&router(Arc::clone(state)), req).await;
    assert_eq!(page.status, StatusCode::BAD_GATEWAY, "{}", page.body);
    page.body
}

#[tokio::test]
async fn why_a_comment_was_not_taken_is_told_in_the_viewers_language() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let refuses = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(|| async { StatusCode::FORBIDDEN });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let unreachable = "http://127.0.0.1:1";

    for (url, locale, expected) in [
        (
            refuses.as_str(),
            "es",
            "la instancia remota ha rechazado el comentario (403)",
        ),
        (refuses.as_str(), "en", "the peer refused the comment (403)"),
        (
            unreachable,
            "es",
            "no se ha podido comentar en la instancia remota, inténtalo más tarde",
        ),
        (unreachable, "en", "commenting on the peer failed, try again later"),
    ] {
        let notice = comment_notice(&state, url, locale).await;
        assert!(notice.contains(expected), "{url} in {locale}: {notice}");
    }
}

/// What a comment for `acme` is refused with, for a viewer in `locale`.
async fn refusal(state: &Arc<FederationState>, locale: &str) -> String {
    let body = serde_json::json!({"peer": "acme", "repo": "acme/demo", "number": 1, "body": "hi"});
    let req = Request::post("/_remote_pulls/comment")
        .header("content-type", "application/json")
        .header("x-gitquarry-user-uid", Uid::new().to_string())
        .header("x-gitquarry-locale", locale)
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    send(&router(Arc::clone(state)), req).await.body
}

async fn store_acme(state: &FederationState, access_level: PeerAccessLevel, banned: bool) {
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: "https://acme.example".to_string(),
        git_base_url: "https://acme.example".to_string(),
        access_level,
        banned,
        ..Default::default()
    };
    let (_, etag) = Peer::get(state.backend.as_ref(), &state.cipher, "acme").await.unwrap();
    access::put_peer(state.backend.as_ref(), &state.cipher, &peer, etag.as_deref())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_comment_that_cannot_be_sent_says_why_in_the_viewers_language() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let both = async |es: &str, en: &str| {
        for (locale, expected) in [("es", es), ("en", en)] {
            let body = refusal(&state, locale).await;
            assert!(body.contains(expected), "{locale}: {body}");
        }
    };
    both("esa instancia no está vinculada", "no such linked peer").await;
    store_acme(&state, PeerAccessLevel::Full, true).await;
    both("la instancia remota está bloqueada", "peer is banned").await;
    store_acme(&state, PeerAccessLevel::BrowseAndFork, false).await;
    both(
        "la instancia remota no tiene permiso para recibir comentarios",
        "peer isn't allowed to receive PR-proxy writes",
    )
    .await;
    store_acme(&state, PeerAccessLevel::Full, false).await;
    both(
        "no has vinculado ninguna credencial para esa instancia",
        "no linked credential for this peer",
    )
    .await;
    let (_, etag) = state.backend.get(".conf/peers/acme.json").await.unwrap();
    state
        .backend
        .put_cas(
            ".conf/peers/acme.json",
            b"not a sealed record".to_vec(),
            etag.as_deref(),
        )
        .await
        .unwrap();
    both(
        "no se puede leer la instancia vinculada, inténtalo más tarde",
        "the linked peer can't be read, try again later",
    )
    .await;
}
