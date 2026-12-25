use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use gitquarry_federation::access;
use gitquarry_federation::domain::peer_credential;
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::state::FederationState;
use gitquarry_federation::validate::PeerTransport;
use gitquarry_federation::web::router;
use gitquarry_test_support::{federation_state, send};
use gitquarry_wire::Uid;
use s3db::Entity;
use std::sync::{Arc, Mutex};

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
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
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
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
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
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
    let uid = Uid::new();
    for key in [
        format!(".conf/peer-tokens/{uid}/acme.json"),
        ".conf/peers/acme.json".to_string(),
    ] {
        let (_, etag) = state.backend.get(&key).await.unwrap();
        let _ = state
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
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, etag.as_deref())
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
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, etag.as_deref())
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
    let _ = state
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

type Seen = Arc<Mutex<Vec<(String, Option<String>, serde_json::Value)>>>;

/// A peer answering every request with `answer`, and the path, `Authorization`
/// and body of each.
async fn peer_answering(answer: impl Fn() -> Response + Clone + Send + Sync + 'static) -> (String, Seen) {
    let seen = Seen::default();
    let log = Arc::clone(&seen);
    let app = axum::Router::new().fallback(move |request: Request<Body>| {
        let (log, answer) = (Arc::clone(&log), answer.clone());
        async move {
            let (parts, body) = request.into_parts();
            let auth = parts.headers.get("authorization");
            let auth = auth.map(|value| value.to_str().unwrap().to_string());
            let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let body = serde_json::from_slice(&body).unwrap_or_default();
            log.lock().unwrap().push((parts.uri.path().to_string(), auth, body));
            answer()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

/// `acme` at `url`, with a credential for `uid`.
async fn link_acme(state: &FederationState, url: &str, uid: &Uid) {
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        access_level: PeerAccessLevel::Full,
        ..Default::default()
    };
    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    let (_, etag) = Peer::get(backend, cipher, "acme").await.unwrap();
    let _ = access::put_peer(backend, cipher, &peer, etag.as_deref()).await.unwrap();
    peer_credential::set(backend, cipher, uid, "acme", "token_secret", "")
        .await
        .unwrap();
}

/// The form for a new merge request as core proxies it.
async fn create(state: &Arc<FederationState>, uid: Option<&Uid>, locale: &str) -> (StatusCode, serde_json::Value) {
    let body = serde_json::json!({
        "peer": "acme", "repo": "acme/demo", "source_repo": "bob/demo", "source_branch": "topic",
        "target_branch": "main", "title": "A title", "description": "Why",
    });
    let mut req = Request::post("/_remote_pulls/create")
        .header("content-type", "application/json")
        .header("x-gitquarry-locale", locale);
    if let Some(uid) = uid {
        req = req.header("x-gitquarry-user-uid", uid.to_string());
    }
    let page = send(
        &router(Arc::clone(state)),
        req.body(Body::from(body.to_string())).unwrap(),
    )
    .await;
    (page.status, serde_json::from_str(&page.body).unwrap())
}

#[tokio::test]
async fn a_merge_request_is_opened_on_the_peer_with_the_viewers_credential() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (url, seen) =
        peer_answering(|| axum::Json(serde_json::json!({ "number": 12, "title": "A title" })).into_response()).await;
    let uid = Uid::new();
    link_acme(&state, &url, &uid).await;

    let (status, answer) = create(&state, Some(&uid), "en").await;

    assert_eq!((status, answer), (StatusCode::OK, serde_json::json!({ "number": 12 })));
    let sent = serde_json::json!({
        "repo": "acme/demo", "source_repo": "bob/demo", "source_branch": "topic",
        "target_branch": "main", "title": "A title", "description": "Why",
    });
    let auth = Some("Bearer token_secret".to_string());
    assert_eq!(*seen.lock().unwrap(), [("/_api/pulls".to_string(), auth, sent)]);
}

/// The same gates as a comment, all before the peer hears of it.
#[tokio::test]
async fn a_merge_request_for_a_peer_that_may_not_take_it_is_not_sent() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let (url, seen) = peer_answering(|| StatusCode::OK.into_response()).await;
    let uid = Uid::new();
    assert_eq!(create(&state, Some(&uid), "en").await.0, StatusCode::NOT_FOUND);
    link_acme(&state, &url, &uid).await;
    assert_eq!(create(&state, None, "en").await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(create(&state, Some(&Uid::new()), "en").await.0, StatusCode::FORBIDDEN);

    let (backend, cipher) = (state.backend.as_ref(), &state.cipher);
    for (level, banned, shown) in [
        (
            PeerAccessLevel::BrowseAndFork,
            false,
            "la instancia remota no tiene permiso para recibir merge requests",
        ),
        (PeerAccessLevel::Full, true, "la instancia remota está bloqueada"),
    ] {
        let (peer, etag) = Peer::get(backend, cipher, "acme").await.unwrap();
        let peer = Peer {
            access_level: level,
            banned,
            ..peer.unwrap()
        };
        let _ = access::put_peer(backend, cipher, &peer, etag.as_deref()).await.unwrap();
        let (status, answer) = create(&state, Some(&uid), "es").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(answer["error"].as_str().unwrap().contains(shown), "{answer}");
    }
    assert!(seen.lock().unwrap().is_empty());
}

/// What the peer says of a repo the token can't see, one that isn't there and
/// a token it doesn't know may differ; what the user is told does not. Its own
/// words are never shown.
#[tokio::test]
async fn why_a_merge_request_was_not_opened_tells_nothing_of_hidden_repos() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let uid = Uid::new();
    let hidden = "your credential can't open them";
    let unconfirmed = "check the list for it before trying again";
    for (status, expected) in [
        (StatusCode::UNAUTHORIZED, hidden),
        (StatusCode::FORBIDDEN, hidden),
        (StatusCode::NOT_FOUND, hidden),
        (StatusCode::UNPROCESSABLE_ENTITY, "check that both branches exist"),
        (StatusCode::TOO_MANY_REQUESTS, "(429)"),
        (StatusCode::BAD_GATEWAY, unconfirmed),
        // Accepted, but with no number to go to.
        (StatusCode::OK, unconfirmed),
    ] {
        let (url, _) = peer_answering(move || (status, r#"{"error":"acme/hidden"}"#).into_response()).await;
        link_acme(&state, &url, &uid).await;
        let (answered, answer) = create(&state, Some(&uid), "en").await;
        let error = answer["error"].as_str().unwrap();
        assert_eq!(answered, StatusCode::BAD_GATEWAY);
        assert!(error.contains(expected), "{status}: {error}");
        assert!(
            !error.contains("acme/hidden") && !error.contains(&url),
            "{status}: {error}"
        );
        if expected == hidden {
            assert!(!error.contains(status.as_str()), "{error}");
        }
    }
    link_acme(&state, "http://127.0.0.1:1", &uid).await;
    let (_, answer) = create(&state, Some(&uid), "es").await;
    let error = answer["error"].as_str().unwrap();
    // It never got there, so there is nothing to look for in the list.
    assert_eq!(
        error,
        "no se ha podido abrir el merge request en la instancia remota, inténtalo más tarde"
    );
}

#[tokio::test]
async fn the_credential_of_a_merge_request_follows_no_redirect_and_no_internal_address() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let uid = Uid::new();
    let (target, reached) = peer_answering(|| axum::Json(serde_json::json!({ "number": 1 })).into_response()).await;
    for status in [StatusCode::TEMPORARY_REDIRECT, StatusCode::PERMANENT_REDIRECT] {
        let to = target.clone();
        let (url, _) =
            peer_answering(move || (status, [("location", format!("{to}/_api/pulls"))]).into_response()).await;
        link_acme(&state, &url, &uid).await;
        assert_eq!(create(&state, Some(&uid), "en").await.0, StatusCode::BAD_GATEWAY);
    }

    for url in [target.clone(), target.replace("http://", "https://")] {
        link_acme(&state, &url, &uid).await;
        let other = tempfile::tempdir().unwrap();
        let mut strict = Arc::into_inner(federation_state(other.path(), "http://127.0.0.1:1")).unwrap();
        strict.backend = Arc::clone(&state.backend);
        strict.peer_transport = PeerTransport::SecureOnly;
        let strict = Arc::new(strict);
        let (status, answer) = create(&strict, Some(&uid), "en").await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{answer}");
    }
    assert!(reached.lock().unwrap().is_empty());
}

/// Core records in its audit trail a write that may have been done (#1079).
#[tokio::test]
async fn a_write_the_peer_neither_took_nor_refused_is_told_apart() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let uid = Uid::new();
    let comment = async || {
        let body = serde_json::json!({"peer": "acme", "repo": "acme/demo", "number": 1, "body": "hi"});
        let req = Request::post("/_remote_pulls/comment")
            .header("content-type", "application/json")
            .header("x-gitquarry-user-uid", uid.to_string())
            .body(Body::from(body.to_string()))
            .unwrap();
        let page = send(&router(Arc::clone(&state)), req).await;
        assert_eq!(page.status, StatusCode::BAD_GATEWAY, "{}", page.body);
        serde_json::from_str::<serde_json::Value>(&page.body).unwrap()
    };
    let unconfirmed = |answer: &serde_json::Value| answer["unconfirmed"] == true;
    for (status, open) in [
        (StatusCode::FORBIDDEN, false),
        (StatusCode::UNPROCESSABLE_ENTITY, false),
        (StatusCode::BAD_GATEWAY, true),
    ] {
        let (url, _) = peer_answering(move || status.into_response()).await;
        link_acme(&state, &url, &uid).await;
        assert_eq!(unconfirmed(&create(&state, Some(&uid), "en").await.1), open, "{status}");
        let answer = comment().await;
        assert_eq!(unconfirmed(&answer), open, "{status}");
        let warned = answer["error"].as_str().unwrap().contains("before trying again");
        assert_eq!(warned, open, "{answer}");
    }
    let (url, _) = peer_answering(|| StatusCode::OK.into_response()).await;
    link_acme(&state, &url, &uid).await;
    assert!(unconfirmed(&create(&state, Some(&uid), "en").await.1), "no number");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hangs_up = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut [0; 1024]).await;
        }
    });
    for (url, open) in [(hangs_up.as_str(), true), ("http://127.0.0.1:1", false)] {
        link_acme(&state, url, &uid).await;
        for answer in [comment().await, create(&state, Some(&uid), "en").await.1] {
            assert_eq!(unconfirmed(&answer), open, "{url}");
            let warned = answer["error"].as_str().unwrap().contains("before trying again");
            assert_eq!(warned, open, "{url}: {answer}");
        }
    }
}
