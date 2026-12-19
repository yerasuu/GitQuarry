//! Drives `artifacts_api::run_server` over a real socket, token and wire
//! version included, the way `gitquarry-artifacts`'s `CoreClient` calls it.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::entities::{Group, User};
use gitquarry_i18n::Locale;
use gitquarry_wire::ipc::{AcceptedTokens, SignedRequestBuilderExt};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const TOKEN: &str = "artifacts-test-token";

struct Server {
    ctx: Arc<AppContext>,
    url: String,
    _bucket: tempfile::TempDir,
}

impl Server {
    async fn start() -> Self {
        let bucket = tempfile::tempdir().unwrap();
        let ctx = Arc::new(gitquarry_test_support::ctx(bucket.path()));
        // run_server only takes an address, so a free port is found by
        // binding and releasing it first.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let server_ctx = Arc::clone(&ctx);
        tokio::spawn(async move {
            gitquarry_core::artifacts_api::run_server(
                &format!("127.0.0.1:{port}"),
                server_ctx,
                AcceptedTokens::new(TOKEN.to_string(), None),
            )
            .await
            .unwrap();
        });
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Server {
            ctx,
            url: format!("http://127.0.0.1:{port}/_internal/artifacts/namespace-permission"),
            _bucket: bucket,
        }
    }

    async fn ask(&self, body: &Value) -> (StatusCode, Option<Value>) {
        let resp = reqwest::Client::new()
            .post(&self.url)
            .signed(TOKEN)
            .json(body)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        (status, resp.json().await.ok())
    }

    /// `ok` of a 200 answer; any other status fails the test.
    async fn decide(&self, username: &str, kind: &str, uid: &str, require: &str) -> bool {
        let body = json!({ "username": username, "owner": { "kind": kind, "uid": uid }, "require": require });
        let (status, json) = self.ask(&body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        json.unwrap()["ok"].as_bool().unwrap()
    }

    /// Overwrites `key` (or creates it) with bytes that don't open.
    async fn corrupt(&self, key: &str) {
        let backend = self.ctx.backend();
        let etag = backend.get(key).await.ok().and_then(|(_, etag)| etag);
        let cas = backend
            .put_cas(key, b"not a sealed object".to_vec(), etag.as_deref())
            .await
            .unwrap();
        assert_eq!(cas, gitquarry_core::storage::Cas::Ok, "corrupting {key}");
    }

    async fn group(&self, name: &str) -> Group {
        access::get_group(self.ctx.backend().as_ref(), &self.ctx.cipher, name)
            .await
            .unwrap()
            .0
            .unwrap()
    }
}

#[tokio::test]
async fn a_user_owns_their_own_namespace_and_nobody_else_s() {
    let server = Server::start().await;
    let alice = gitquarry_test_support::account(&server.ctx, "alice", None).await;
    let bob = gitquarry_test_support::account(&server.ctx, "bob", None).await;
    assert!(server.decide("alice", "user", alice.uid.as_str(), "owner").await);
    assert!(!server.decide("alice", "user", bob.uid.as_str(), "guest").await);
}

/// A member of `acme` holds their tier in `acme/team` too, as on its repos,
/// and nothing above it.
#[tokio::test]
async fn a_group_member_holds_their_tier_in_the_group_and_its_subgroups() {
    let server = Server::start().await;
    let alice = gitquarry_test_support::account(&server.ctx, "alice", None).await;
    gitquarry_test_support::account(&server.ctx, "bob", None).await;
    gitquarry_test_support::account(&server.ctx, "carol", None).await;
    group::create(&server.ctx, "acme", None, alice.uid.clone(), None, Locale::En)
        .await
        .unwrap()
        .unwrap();
    let (acme, etag) = access::get_group(server.ctx.backend().as_ref(), &server.ctx.cipher, "acme")
        .await
        .unwrap();
    let mut acme = acme.unwrap();
    group::set_member(&server.ctx, &mut acme, "bob", "developer", Locale::En)
        .await
        .unwrap();
    access::put_group(
        server.ctx.backend().as_ref(),
        &server.ctx.cipher,
        &acme,
        etag.as_deref(),
    )
    .await
    .unwrap();
    group::create(&server.ctx, "team", None, alice.uid.clone(), Some(&acme), Locale::En)
        .await
        .unwrap()
        .unwrap();
    let team = server.group("acme/team").await;

    for uid in [acme.uid.as_str(), team.uid.as_str()] {
        assert!(server.decide("bob", "group", uid, "developer").await);
        assert!(!server.decide("bob", "group", uid, "maintainer").await);
        assert!(!server.decide("carol", "group", uid, "guest").await);
    }
}

/// A missing account holds nothing; it must still be a 200, since artifacts
/// reads any other status as core being down.
#[tokio::test]
async fn a_missing_user_or_group_is_denied() {
    let server = Server::start().await;
    let alice = gitquarry_test_support::account(&server.ctx, "alice", None).await;
    assert!(!server.decide("nobody", "user", alice.uid.as_str(), "guest").await);
    let missing = "0".repeat(32);
    assert!(!server.decide("alice", "group", &missing, "guest").await);
}

#[tokio::test]
async fn a_request_without_the_right_token_is_a_401() {
    let server = Server::start().await;
    let body = json!({ "username": "alice", "owner": { "kind": "user", "uid": "0".repeat(32) }, "require": "guest" });
    let client = reqwest::Client::new();
    let unsigned = client.post(&server.url).json(&body).send().await.unwrap();
    assert_eq!(unsigned.status(), StatusCode::UNAUTHORIZED);
    let wrong = client
        .post(&server.url)
        .signed("not-the-token")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn malformed_requests_are_a_400() {
    let server = Server::start().await;
    let uid = "0".repeat(32);
    let bad = [
        json!({ "username": "", "owner": { "kind": "user", "uid": uid }, "require": "guest" }),
        json!({ "username": "a/b", "owner": { "kind": "user", "uid": uid }, "require": "guest" }),
        json!({ "username": "alice", "owner": { "kind": "user", "uid": "" }, "require": "guest" }),
        json!({ "username": "alice", "owner": { "kind": "group", "uid": "../x" }, "require": "guest" }),
        json!({ "username": "alice", "owner": { "kind": "repo", "uid": uid }, "require": "guest" }),
        json!({ "username": "alice", "owner": { "kind": "user", "uid": uid }, "require": "admin" }),
        json!({ "username": "alice", "owner": { "kind": "user", "uid": uid } }),
    ];
    for body in bad {
        let (status, _) = server.ask(&body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
}

/// A read that fails must not come back as `ok: false`: artifacts would
/// refuse the publish and hide the fault.
#[tokio::test]
async fn a_user_or_group_that_does_not_decrypt_is_a_500() {
    let server = Server::start().await;
    let alice = gitquarry_test_support::account(&server.ctx, "alice", None).await;
    server.corrupt(&User::COLLECTION.key("mallory").unwrap()).await;
    let body =
        json!({ "username": "mallory", "owner": { "kind": "user", "uid": alice.uid.as_str() }, "require": "guest" });
    let (status, json) = server.ask(&body).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(json.is_none_or(|j| j.get("ok").is_none()));

    group::create(&server.ctx, "acme", None, alice.uid.clone(), None, Locale::En)
        .await
        .unwrap()
        .unwrap();
    let acme = server.group("acme").await;
    server.corrupt(&Group::COLLECTION.key("acme").unwrap()).await;
    let body =
        json!({ "username": "alice", "owner": { "kind": "group", "uid": acme.uid.as_str() }, "require": "guest" });
    let (status, _) = server.ask(&body).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}
