//! What a failed request says to whoever made it: never a bucket path, a
//! loopback or peer URL, or a peer's own text (CWE-209).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitquarry_federation::access;
use gitquarry_federation::entities::{Peer, PeerAccessLevel};
use gitquarry_federation::gossip::GossipCandidateWire;
use gitquarry_federation::state::FederationState;
use gitquarry_federation::web::router;
use gitquarry_test_support::{Page, federation_state, send};
use gitquarry_wire::Uid;
use s3db::{Backend, Cas, DeleteOutcome};
use std::path::Path;
use std::sync::Arc;

const BUCKET_PATH: &str = "/srv/internal/bucket";

/// Fails everything the way a real driver does, naming where it looked.
#[derive(Debug)]
struct Down;

#[async_trait::async_trait]
impl Backend for Down {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        anyhow::bail!("reading {BUCKET_PATH}/{key}")
    }
    async fn put_cas(&self, key: &str, _body: Vec<u8>, _expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        anyhow::bail!("writing {BUCKET_PATH}/{key}")
    }
    async fn delete(&self, key: &str) -> anyhow::Result<DeleteOutcome> {
        anyhow::bail!("deleting {BUCKET_PATH}/{key}")
    }
    async fn delete_many(&self, _keys: &[String]) -> anyhow::Result<DeleteOutcome> {
        anyhow::bail!("deleting under {BUCKET_PATH}")
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        anyhow::bail!("listing {BUCKET_PATH}/{prefix}")
    }
    async fn put_stream(&self, key: &str, _source: &Path) -> anyhow::Result<()> {
        anyhow::bail!("writing {BUCKET_PATH}/{key}")
    }
    async fn get_stream(&self, key: &str, _dest: &Path) -> anyhow::Result<()> {
        anyhow::bail!("reading {BUCKET_PATH}/{key}")
    }
    async fn get_range(&self, key: &str, _offset: u64, _len: u64) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("reading {BUCKET_PATH}/{key}")
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

async fn post(state: &Arc<FederationState>, path: &str, content_type: &str, body: impl Into<Body>) -> Page {
    let req = Request::post(path)
        .header("x-gitquarry-user", "alice")
        .header("x-gitquarry-user-uid", "alice-uid")
        .header("content-type", content_type)
        .body(body.into())
        .unwrap();
    send(&router(Arc::clone(state)), req).await
}

/// `acme` at `url`, `Full`, with a credential of `alice-uid` for it.
async fn link_acme(state: &FederationState, url: &str) {
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: url.to_string(),
        git_base_url: url.to_string(),
        access_level: PeerAccessLevel::Full,
        link_id: "link-1".to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
    let uid = Uid::from("alice-uid".to_string());
    access::set_peer_credential(state.backend.as_ref(), &state.cipher, &uid, &peer, "secret", "")
        .await
        .unwrap();
}

#[tokio::test]
async fn a_storage_failure_never_shows_the_bucket_on_a_page() {
    let core = serve(
        axum::Router::new()
            .route(
                "/_internal/repos/uid-for-name",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "uid": "repo-uid" })) }),
            )
            .route(
                "/_internal/authorize",
                axum::routing::post(|| async { axum::Json(serde_json::json!({ "ok": true })) }),
            ),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FederationState {
        backend: Arc::new(Down),
        ..Arc::unwrap_or_clone(federation_state(dir.path(), &format!("{core}/_internal")))
    });
    for (path, form) in [
        ("/_account/tokens", "action=create&label=x&repos=alice%2Fdemo"),
        ("/_account/tokens", "action=revoke&uid=some-uid"),
        ("/_account/tokens", "action=link_peer&peer=acme&secret=s"),
        ("/_account/tokens", "action=unlink_peer&peer=acme"),
        ("/_peers", "action=delete_peer&name=acme"),
        ("/_peers", "action=set_access_level&name=acme&access_level=full"),
        ("/_peers", "action=ban_peer&name=acme&reason=spam"),
        ("/_peers", "action=unban_peer&name=acme"),
        ("/_peers", "action=set_rate_limit&name=acme&rate_limit=5"),
        ("/_peers", "action=request_sister&name=acme"),
    ] {
        let page = post(&state, path, "application/x-www-form-urlencoded", form).await;
        assert!(!page.body.contains(BUCKET_PATH), "{form}: {}", page.body);
        assert!(
            page.body.contains("try again later") || page.body.contains("still"),
            "{form}: {}",
            page.body
        );
    }
}

#[tokio::test]
async fn a_bad_form_still_says_what_is_wrong_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1/_internal");
    for (path, form, told) in [
        ("/_account/tokens", "action=create&label=x", "at least one repo"),
        (
            "/_account/tokens",
            "action=link_peer&peer=nobody&secret=s",
            "no such linked peer",
        ),
        (
            "/_account/tokens",
            "action=link_peer&peer=nobody",
            "empty or too-long secret",
        ),
        (
            "/_peers",
            "action=add_peer&name=acme&web_base_url=nope",
            "invalid instance URL",
        ),
        ("/_peers", "action=ban_peer&name=acme", "a ban needs a reason"),
        ("/_peers", "action=request_sister&name=nobody", "no such linked peer"),
    ] {
        let page = post(&state, path, "application/x-www-form-urlencoded", form).await;
        assert!(page.body.contains(told), "{form}: {}", page.body);
    }
}

#[tokio::test]
async fn a_peer_that_refuses_a_comment_is_reported_without_its_text_or_address() {
    let peer = serve(axum::Router::new().route(
        "/_api/pulls/comment",
        axum::routing::post(|| async { (StatusCode::FORBIDDEN, "<b>visit evil.example</b>") }),
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1/_internal");
    link_acme(&state, &peer).await;
    let comment = serde_json::json!({ "peer": "acme", "repo": "acme/demo", "number": 1, "body": "hi" }).to_string();
    let page = post(&state, "/_remote_pulls/comment", "application/json", comment).await;
    assert_eq!(page.status, StatusCode::BAD_GATEWAY);
    assert_eq!(page.body, r#"{"error":"the peer refused the comment (403)"}"#);
}

#[tokio::test]
async fn a_fork_that_fails_never_names_core_or_the_peer_url() {
    let peer = serve(axum::Router::new().route(
        "/_api/repos",
        axum::routing::get(|| async { axum::Json(serde_json::json!([{ "name": "acme/demo", "description": null }])) }),
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1/_internal");
    link_acme(&state, &peer).await;
    let fork = |source: &str| {
        serde_json::json!({
            "peer_name": "acme", "source_repo_name": source, "dest_full_name": "alice/demo",
            "dest_owner_kind": "user", "dest_owner_uid": "alice-uid", "acting_username": "alice", "acting_uid": "alice-uid",
        })
        .to_string()
    };
    let core_down = post(&state, "/_internal-out/fork", "application/json", fork("acme/demo")).await;
    assert!(core_down.body.contains(r#""ok":false"#), "{}", core_down.body);
    assert!(!core_down.body.contains("127.0.0.1"), "{}", core_down.body);

    let unlisted = post(&state, "/_internal-out/fork", "application/json", fork("acme/other")).await;
    assert!(
        unlisted.body.contains("lists no public repo acme/other"),
        "{}",
        unlisted.body
    );
}

/// Core forks for that account alone, whoever has the name by then (#1605).
#[tokio::test]
async fn a_fork_reaches_core_with_the_account_that_asked_for_it_or_not_at_all() {
    let peer = serve(axum::Router::new().route(
        "/_api/repos",
        axum::routing::get(|| async { axum::Json(serde_json::json!([{ "name": "acme/demo", "description": null }])) }),
    ))
    .await;
    let (asked, mut forks) = tokio::sync::mpsc::unbounded_channel();
    let core = serve(axum::Router::new().route(
        "/_internal/repos/fork-from-remote",
        axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| async move {
            asked.send(body).unwrap();
            axum::Json(serde_json::json!({ "ok": true, "repo_uid": "new-uid" }))
        }),
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), &format!("{core}/_internal"));
    link_acme(&state, &peer).await;
    let mut fork = serde_json::json!({
        "peer_name": "acme", "source_repo_name": "acme/demo", "dest_full_name": "team/demo",
        "dest_owner_kind": "group", "dest_owner_uid": "team-uid", "acting_username": "alice",
    });

    let unsaid = post(&state, "/_internal-out/fork", "application/json", fork.to_string()).await;
    assert_eq!(unsaid.status, StatusCode::BAD_REQUEST, "{}", unsaid.body);
    assert!(forks.try_recv().is_err(), "core was asked for it");

    fork["acting_uid"] = "alice-uid".into();
    let made = post(&state, "/_internal-out/fork", "application/json", fork.to_string()).await;
    assert!(made.body.contains(r#""ok":true"#), "{}", made.body);
    assert_eq!(forks.try_recv().unwrap()["acting_uid"], "alice-uid");
}

fn announced(state: Arc<FederationState>) -> FederationState {
    FederationState {
        self_announce: Some(GossipCandidateWire {
            name: "me".to_string(),
            web_base_url: "https://me.example".to_string(),
            git_base_url: "https://me.example".to_string(),
        }),
        ..Arc::unwrap_or_clone(state)
    }
}

/// Nothing listens on port 1.
const DEAD_PEER: &str = "http://127.0.0.1:1";

#[tokio::test]
async fn a_sister_request_that_cannot_reach_the_peer_does_not_name_its_address() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(announced(federation_state(dir.path(), "http://127.0.0.1:1/_internal")));
    link_acme(&state, DEAD_PEER).await;
    let form = "action=request_sister&name=acme";
    let page = post(&state, "/_peers", "application/x-www-form-urlencoded", form).await;
    let banner = page.body.split("<table").next().unwrap();
    assert!(banner.contains("sister requested locally"), "{banner}");
    assert!(banner.contains("try again later"), "{banner}");
    assert!(!banner.contains(DEAD_PEER), "{banner}");
}

/// Anyone can call it.
#[tokio::test]
async fn a_failed_handshake_tells_the_caller_nothing_internal() {
    let dir = tempfile::tempdir().unwrap();
    let live = announced(federation_state(dir.path(), "http://127.0.0.1:1/_internal"));
    link_acme(&live, DEAD_PEER).await;
    gitquarry_federation::sister::request(live.backend.as_ref(), &live.cipher, "acme")
        .await
        .unwrap();
    let down = FederationState {
        backend: Arc::new(Down),
        ..live.clone()
    };
    let offer = |name: &str| serde_json::json!({ "instance_name": name, "secret": "shh" }).to_string();
    for state in [Arc::new(live.clone()), Arc::new(down)] {
        let page = post(
            &state,
            "/_federation/sister/handshake",
            "application/json",
            offer("acme"),
        )
        .await;
        assert_eq!(page.status, StatusCode::BAD_GATEWAY, "{}", page.body);
        assert!(!page.body.contains(BUCKET_PATH), "{}", page.body);
        assert!(!page.body.contains(DEAD_PEER), "{}", page.body);
    }
    let page = post(
        &Arc::new(live),
        "/_federation/sister/handshake",
        "application/json",
        offer("../x"),
    )
    .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST);
    assert!(page.body.contains("invalid peer name"), "{}", page.body);
}

/// Core would tell the user a valid token is wrong.
#[tokio::test]
async fn a_token_that_cannot_be_looked_up_is_not_reported_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(FederationState {
        backend: Arc::new(Down),
        ..Arc::unwrap_or_clone(federation_state(dir.path(), "http://127.0.0.1:1/_internal"))
    });
    let ask = r#"{"secret":"token_x","repo_uid":"uid"}"#;
    let page = post(&state, "/_internal-out/tokens/resolve", "application/json", ask).await;
    assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{}", page.body);
    assert!(!page.body.contains(BUCKET_PATH), "{}", page.body);
}

/// The bucket it wraps, where nothing can be deleted.
#[derive(Debug)]
struct Undeletable(Arc<dyn Backend>);

#[async_trait::async_trait]
impl Backend for Undeletable {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.0.get(key).await
    }
    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        self.0.put_cas(key, body, expected_etag).await
    }
    async fn delete(&self, key: &str) -> anyhow::Result<DeleteOutcome> {
        anyhow::bail!("deleting {BUCKET_PATH}/{key}")
    }
    async fn delete_many(&self, _keys: &[String]) -> anyhow::Result<DeleteOutcome> {
        anyhow::bail!("deleting under {BUCKET_PATH}")
    }
    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.0.list_prefix(prefix).await
    }
    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.0.put_stream(key, source).await
    }
    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.0.get_stream(key, dest).await
    }
    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.0.get_range(key, offset, len).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn unlinking_a_peer_the_bucket_keeps_is_not_reported_done() {
    let dir = tempfile::tempdir().unwrap();
    let state = federation_state(dir.path(), "http://127.0.0.1:1/_internal");
    let peer = Peer {
        name: "acme".to_string(),
        web_base_url: DEAD_PEER.to_string(),
        git_base_url: DEAD_PEER.to_string(),
        ..Default::default()
    };
    let _ = access::put_peer(state.backend.as_ref(), &state.cipher, &peer, None)
        .await
        .unwrap();
    let state = Arc::new(FederationState {
        backend: Arc::new(Undeletable(Arc::clone(&state.backend))),
        ..state.as_ref().clone()
    });
    let form = "action=delete_peer&name=acme";
    let page = post(&state, "/_peers", "application/x-www-form-urlencoded", form).await;
    assert!(page.body.contains("it is still linked"), "{}", page.body);
    assert!(!page.body.contains(BUCKET_PATH), "{}", page.body);
}
