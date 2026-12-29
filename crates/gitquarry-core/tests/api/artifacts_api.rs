//! Drives `artifacts_api::run_server` over a real socket, token and wire
//! version included, the way `gitquarry-artifacts`'s `CoreClient` calls it.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::entities::{Group, User};
use gitquarry_core::storage::audit;
use gitquarry_i18n::Locale;
use gitquarry_test_support::in_process;
use gitquarry_wire::ipc::{AcceptedTokens, SignedRequestBuilderExt};
use reqwest::StatusCode;
use s3db::Entity;
use serde_json::{Value, json};
use std::sync::Arc;

const TOKEN: &str = "artifacts-test-token";

struct Server {
    ctx: Arc<AppContext>,
    url: String,
    _bucket: tempfile::TempDir,
}

impl Server {
    async fn start() -> Self {
        let bucket = tempfile::tempdir().unwrap();
        let ctx = gitquarry_test_support::ctx(bucket.path());
        Self::serve(ctx, bucket).await
    }

    async fn serve(ctx: AppContext, bucket: tempfile::TempDir) -> Self {
        let ctx = Arc::new(ctx);
        let server_ctx = Arc::clone(&ctx);
        let address = in_process::serve(move |address| {
            let ctx = Arc::clone(&server_ctx);
            let accepted = AcceptedTokens::new(TOKEN.to_string(), None);
            async move { gitquarry_core::artifacts_api::run_server(&address, ctx, accepted).await }
        })
        .await;
        Server {
            ctx,
            url: format!("http://{address}/_internal/artifacts"),
            _bucket: bucket,
        }
    }

    async fn ask(&self, body: &Value) -> (StatusCode, Option<Value>) {
        self.post("namespace-permission", body).await
    }

    async fn post(&self, route: &str, body: &Value) -> (StatusCode, Option<Value>) {
        let resp = reqwest::Client::new()
            .post(format!("{}/{route}", self.url))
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
    let _ = group::create(&server.ctx, "acme", None, alice.uid.clone(), None, Locale::En)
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
    let _ = access::put_group(
        server.ctx.backend().as_ref(),
        &server.ctx.cipher,
        &acme,
        etag.as_deref(),
    )
    .await
    .unwrap();
    let _ = group::create(&server.ctx, "team", None, alice.uid.clone(), Some(&acme), Locale::En)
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
    for route in ["namespace-permission", "package-removal"] {
        let post = || client.post(format!("{}/{route}", server.url)).json(&body);
        let unsigned = post().send().await.unwrap();
        assert_eq!(unsigned.status(), StatusCode::UNAUTHORIZED);
        let wrong = post().signed("not-the-token").send().await.unwrap();
        assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    }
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

    let _ = group::create(&server.ctx, "acme", None, alice.uid.clone(), None, Locale::En)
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

#[tokio::test]
async fn a_package_removal_is_in_the_instance_s_audit_trail() {
    let server = Server::start().await;
    let alice = gitquarry_test_support::account(&server.ctx, "alice", None).await;
    let report = |username: &str, uid: &str, versions: &[String], whole: bool, complete: bool| {
        json!({
            "username": username,
            "owner": { "kind": "user", "uid": uid },
            "removal": {
                "format": "npm",
                "name": "@alice/pad",
                "versions": versions,
                "package_removed": whole,
                "freed_bytes": 9,
            },
            "complete": complete,
        })
    };
    let one = ["1.0.0".to_string()];
    let many: Vec<_> = (0..60).map(|i| format!("2.0.{i}")).collect();
    let gone = "0".repeat(32);
    let token = "a".repeat(32);
    let mut by_token = report("carol", alice.uid.as_str(), &one, true, true);
    by_token["token"] = json!(token);
    let mut bad_token = by_token.clone();
    bad_token["token"] = json!("a by=token:b");
    for body in [
        by_token,
        report("alice", alice.uid.as_str(), &one, false, true),
        report("bob", &gone, &many, true, true),
        report("bob", &gone, &one, false, false),
    ] {
        assert_eq!(server.post("package-removal", &body).await.0, StatusCode::OK, "{body}");
    }
    for bad in [
        report("a/b", alice.uid.as_str(), &one, false, true),
        report("alice", "../x", &one, false, true),
        json!({ "username": "alice" }),
        bad_token,
    ] {
        assert_eq!(server.post("package-removal", &bad).await.0, StatusCode::BAD_REQUEST);
    }

    let entries = audit::list_recent(&server.ctx.backend(), &server.ctx.cipher)
        .await
        .unwrap();
    let recorded = |actor: &str, action: &str, target: &str| {
        let mut found = entries
            .iter()
            .filter(|e| e.actor == actor && e.action == action && e.target == target);
        let entry = found.next().unwrap_or_else(|| panic!("no {action} of {target}"));
        entry.detail.clone().unwrap()
    };
    assert_eq!(
        recorded("alice", "package.delete_version", "alice/npm/@alice/pad"),
        "1.0.0"
    );
    assert_eq!(
        recorded("carol", "package.delete", "alice/npm/@alice/pad"),
        format!("by=token:{token} 1.0.0")
    );
    let missing_owner = format!("user:{gone}/npm/@alice/pad");
    let detail = recorded("bob", "package.delete", &missing_owner);
    assert!(
        detail.starts_with("2.0.0, 2.0.1,") && detail.ends_with("2.0.49 and 10 more"),
        "{detail}"
    );
    assert_eq!(
        recorded("bob", "package.delete_version", &missing_owner),
        "1.0.0 (the delete then failed)"
    );
    assert_eq!(entries.iter().filter(|e| e.action.starts_with("package.")).count(), 4);
}

/// A publish or a delete is allowed by this answer alone.
#[tokio::test]
async fn a_member_another_process_has_just_removed_may_no_longer_publish() {
    let bucket = tempfile::tempdir().unwrap();
    let elsewhere = gitquarry_test_support::ctx(bucket.path());
    let ctx = AppContext {
        backend: Arc::new(s3db::CachedBackend::new(
            elsewhere.backend(),
            s3db::CacheConfig::default(),
        )),
        cipher: Arc::clone(&elsewhere.cipher),
        ..gitquarry_test_support::ctx(&bucket.path().join("server"))
    };
    let server = Server::serve(ctx, bucket).await;
    let alice = gitquarry_test_support::account(&elsewhere, "alice", None).await;
    gitquarry_test_support::account(&elsewhere, "bob", None).await;
    let _ = group::create(&elsewhere, "acme", None, alice.uid.clone(), None, Locale::En)
        .await
        .unwrap()
        .unwrap();
    let backend = elsewhere.backend();
    let read = || async {
        let (acme, etag) = access::get_group(backend.as_ref(), &elsewhere.cipher, "acme")
            .await
            .unwrap();
        (acme.unwrap(), etag)
    };
    let (mut acme, etag) = read().await;
    group::set_member(&elsewhere, &mut acme, "bob", "developer", Locale::En)
        .await
        .unwrap();
    let _ = access::put_group(backend.as_ref(), &elsewhere.cipher, &acme, etag.as_deref())
        .await
        .unwrap();
    assert!(server.decide("bob", "group", acme.uid.as_str(), "developer").await);

    let (mut acme, etag) = read().await;
    acme.members.clear();
    let _ = access::put_group(backend.as_ref(), &elsewhere.cipher, &acme, etag.as_deref())
        .await
        .unwrap();

    assert!(!server.decide("bob", "group", acme.uid.as_str(), "developer").await);
}
