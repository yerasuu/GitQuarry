use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::access;
use gitquarry_federation::entities::Peer;
use gitquarry_federation::gossip::GossipCandidateWire;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web::router;
use gitquarry_test_support::{Page, federation_state, send};
use gitquarry_wire::InstanceInfo;
use std::sync::Arc;

fn get(uri: &str) -> Request<Body> {
    Request::get(uri).body(Body::empty()).unwrap()
}

#[tokio::test]
async fn banned_peers_lists_only_banned_ones_with_reason_and_actor() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let linked = Peer {
        name: "good-peer".to_string(),
        web_base_url: "https://good.example".to_string(),
        git_base_url: "https://good.example".to_string(),
        linked_at: String::new(),
        access_level: Default::default(),
        banned: false,
        ban_reason: None,
        banned_at: None,
        banned_by: String::new(),
        ..Default::default()
    };
    let banned = Peer {
        name: "bad-peer".to_string(),
        web_base_url: "https://bad.example".to_string(),
        git_base_url: "https://bad.example".to_string(),
        linked_at: String::new(),
        access_level: Default::default(),
        banned: true,
        ban_reason: Some("spamming forks".to_string()),
        banned_at: Some("2026-08-06T00:00:00Z".to_string()),
        banned_by: "alice".to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &linked, None)
        .await
        .unwrap();
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &banned, None)
        .await
        .unwrap();

    let Page { status, body, .. } = send(&router(Arc::clone(&state)), get("/_api/banned-peers")).await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    let list = json.as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["peer_name"], "bad-peer");
    assert_eq!(list[0]["ban_reason"], "spamming forks");
    assert_eq!(list[0]["banned_by"], "alice");
}

#[tokio::test]
async fn instance_get_reports_a_live_count_of_currently_banned_peers() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");

    let body = send(&router(Arc::clone(&state)), get("/_api/instance")).await.body;
    let info: InstanceInfo = serde_json::from_str(&body).unwrap();
    assert_eq!(info.total_bans_issued, 0);

    for name in ["bad-1", "bad-2"] {
        let peer = Peer {
            name: name.to_string(),
            web_base_url: "https://bad.example".to_string(),
            git_base_url: "https://bad.example".to_string(),
            linked_at: String::new(),
            access_level: Default::default(),
            banned: true,
            ban_reason: Some("abuse".to_string()),
            banned_at: None,
            banned_by: "alice".to_string(),
            ..Default::default()
        };
        let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
            .await
            .unwrap();
    }

    let body = send(&router(Arc::clone(&state)), get("/_api/instance")).await.body;
    let info: InstanceInfo = serde_json::from_str(&body).unwrap();
    assert_eq!(info.total_bans_issued, 2);
}

fn assert_name_hides(body: &str, secret: &str) -> InstanceInfo {
    assert!(!body.contains(secret), "{body} leaks {secret}");
    serde_json::from_str(body).unwrap()
}

#[tokio::test]
async fn instance_get_does_not_expose_a_local_bucket_path() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let path = dir.path().to_string_lossy().to_string();

    let body = send(&router(Arc::clone(&state)), get("/_api/instance")).await.body;
    let info = assert_name_hides(&body, &path);
    assert_eq!(info.name, "gitquarry");
}

#[tokio::test]
async fn instance_get_names_the_instance_by_its_announced_host() {
    let dir = tempfile::tempdir().unwrap();
    let base = federation_state(dir.path(), "http://127.0.0.1:1");
    let state = Arc::new(FederationState {
        self_announce: Some(GossipCandidateWire {
            name: dir.path().to_string_lossy().to_string(),
            web_base_url: "https://git.example.org/".to_string(),
            git_base_url: "https://git.example.org/".to_string(),
        }),
        ..(*base).clone()
    });

    let body = send(&router(state), get("/_api/instance")).await.body;
    let info = assert_name_hides(&body, &dir.path().to_string_lossy());
    assert_eq!(info.name, "git.example.org");
}

#[tokio::test]
async fn the_repo_listing_says_so_when_core_is_down_instead_of_listing_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1");
    let app = router(Arc::clone(&state));
    for uri in ["/_api/repos", "/_api/repos/acme/demo"] {
        let page = send(&app, get(uri)).await;
        assert_eq!(page.status, axum::http::StatusCode::BAD_GATEWAY, "{uri}: {}", page.body);
        assert!(!page.body.contains("127.0.0.1"), "{}", page.body);
    }
}

/// What core answers to a `core_internal_url` without `/_internal`.
#[tokio::test]
async fn the_repo_listing_never_reads_a_404_from_core_as_no_repos() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let core = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, axum::Router::new()).await });
    let dir = tempfile::tempdir().unwrap();

    let page = send(&router(federation_state(dir.path(), &core)), get("/_api/repos")).await;

    assert_eq!(page.status, axum::http::StatusCode::BAD_GATEWAY, "{}", page.body);
}

#[tokio::test]
async fn an_answer_to_a_token_is_never_cached_nor_shared_with_anonymous_callers() {
    let dir = tempfile::tempdir().unwrap();
    let app = router(federation_state(dir.path(), "http://127.0.0.1:1"));
    for uri in ["/_api/repos", "/_api/repos/acme/demo", "/_api/pulls?repo=acme/demo"] {
        let anonymous = send(&app, get(uri)).await;
        assert_eq!(anonymous.headers["vary"], "Authorization", "{uri}");
        let with_token = Request::get(uri)
            .header("authorization", "Bearer token_x")
            .body(Body::empty())
            .unwrap();
        let page = send(&app, with_token).await;
        assert_eq!(page.headers["vary"], "Authorization", "{uri}");
        assert_eq!(page.headers["cache-control"], "no-store", "{uri}");
    }
}

/// Lists one public repo, and fails to look at the token's own.
async fn core_failing_on_token_repos() -> String {
    let app = axum::Router::new()
        .route(
            "/_internal/repos/public",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!([{ "name": "acme/demo", "description": null }]))
            }),
        )
        .route(
            "/_internal/repos/visible",
            axum::routing::post(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/_internal", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// The caller takes the list for complete: one that lacks a repo only because
/// it couldn't be read says the token lost it.
#[tokio::test]
async fn a_token_s_listing_is_an_error_when_its_repos_cannot_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &core_failing_on_token_repos().await);
    let (token, secret) = gitquarry_federation::domain::token::create(
        state.backend.as_ref(),
        &state.cipher,
        &gitquarry_test_support::token_owner("alice"),
        "listing",
        [gitquarry_wire::Uid::from("uid-secret".to_string())]
            .into_iter()
            .collect(),
        false,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let app = router(Arc::clone(&state));
    let with = |secret: &str| {
        Request::get("/_api/repos")
            .header("authorization", format!("Bearer {secret}"))
            .body(Body::empty())
            .unwrap()
    };
    let page = send(&app, with(&secret)).await;
    assert_eq!(page.status, StatusCode::BAD_GATEWAY, "{}", page.body);

    let key = s3db::list_all_keys(state.backend.as_ref(), "")
        .await
        .unwrap()
        .into_iter()
        .find(|key| key.ends_with(&format!("{}.json", token.uid)) && !key.contains("/index/"))
        .expect("the token's record");
    let (_, etag) = state.backend.get(&key).await.unwrap();
    let _ = state
        .backend
        .put_cas(&key, b"not a sealed record".to_vec(), etag.as_deref())
        .await
        .unwrap();
    let page = send(&app, with(&secret)).await;
    assert_eq!(page.status, StatusCode::BAD_GATEWAY, "{}", page.body);

    // One that resolves to nothing still sees what everyone does.
    let page = send(&app, with("token_unknown")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("acme/demo"));
}
