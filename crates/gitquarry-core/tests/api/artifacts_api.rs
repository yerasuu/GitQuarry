//! Drives `artifacts_api::run_server` over a real socket, token and wire
//! version included, the way `gitquarry-artifacts`'s `CoreClient` calls it.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::group;
use gitquarry_core::auth::domain::pat::{self, Edit, EditOutcome, Lifetime, Widening};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Group, Permission, PersonalAccessToken, User};
use gitquarry_core::auth::token_permissions::{Permissions, Within};
use gitquarry_core::storage::audit;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::in_process;
use gitquarry_test_support::namespaces::{group_of, owned_repo, set_role};
use gitquarry_wire::ipc::{AcceptedTokens, SignedRequestBuilderExt};
use reqwest::StatusCode;
use s3db::Entity;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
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

    /// `ok` of a 200 answer about the account `username` names now; any other status
    /// fails the test.
    async fn decide(&self, username: &str, kind: &str, uid: &str, require: &str) -> bool {
        let (user, _) = access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, username)
            .await
            .unwrap();
        let account = user.map_or_else(Uid::new, |user| user.uid);
        self.decide_for((username, &account), kind, uid, require).await
    }

    /// [`Self::decide`] for the account `who.1`, whoever the name `who.0` is now.
    async fn decide_for(&self, who: (&str, &Uid), kind: &str, uid: &str, require: &str) -> bool {
        let owner = json!({ "kind": kind, "uid": uid });
        let body = json!({ "username": who.0, "user_uid": who.1, "owner": owner, "require": require });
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

/// What the token had when the request came in may be gone by the time artifacts
/// asks, so core judges the one that is stored.
#[tokio::test]
async fn a_request_by_a_token_is_held_to_what_that_token_holds_now() {
    let server = Server::start().await;
    let ctx = &server.ctx;
    let alice = gitquarry_test_support::account(ctx, "alice", None).await;
    let bob = gitquarry_test_support::account(ctx, "bob", None).await;
    let team = group_of(ctx, &alice.uid, "team", None).await;
    let web = group_of(ctx, &alice.uid, "web", Some(&team)).await;
    let other = group_of(ctx, &alice.uid, "other", None).await;
    set_role(ctx, &team, "bob", Some("developer")).await;

    let make = async |owner: &User, scope: ApiScope, places: Within| {
        let grant = ApiGrant::from(Permissions {
            packages_in: Some(places),
            ..Permissions::from(BTreeSet::from([scope]))
        });
        let made = pat::create_api(ctx, &owner.uid, "ci", BTreeMap::new(), grant, Lifetime::Default).await;
        made.unwrap().unwrap().0.uid
    };
    let holds = async |username: &str, token: &Uid, group: &Group, require: &str| {
        let account = if username == "alice" { &alice.uid } else { &bob.uid };
        let owner = json!({ "kind": "group", "uid": group.uid });
        let body =
            json!({ "username": username, "user_uid": account, "token": token, "owner": owner, "require": require });
        let (status, answer) = server.ask(&body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        answer.unwrap()["ok"].as_bool().unwrap()
    };
    let in_team = || Within::Listed([team.uid.clone()].into());

    let writer = make(&alice, ApiScope::PackagesWrite, in_team()).await;
    // `packages:write` is all a delete asks of a token, whatever it asks of its owner.
    for require in ["reporter", "developer", "maintainer"] {
        assert!(holds("alice", &writer, &team, require).await, "{require}");
        assert!(holds("alice", &writer, &web, require).await, "{require}");
        assert!(!holds("alice", &writer, &other, require).await, "{require}");
    }
    let reader = make(&alice, ApiScope::PackagesRead, in_team()).await;
    assert!(holds("alice", &reader, &team, "reporter").await);
    assert!(!holds("alice", &reader, &team, "developer").await);
    let everywhere = make(&alice, ApiScope::PackagesWrite, Within::Own).await;
    assert!(holds("alice", &everywhere, &other, "maintainer").await);

    // Its owner's own permission still caps it.
    let bobs = make(&bob, ApiScope::PackagesWrite, Within::Own).await;
    assert!(holds("bob", &bobs, &team, "developer").await);
    assert!(!holds("bob", &bobs, &team, "maintainer").await);
    assert!(!holds("bob", &bobs, &other, "reporter").await);

    // Nor does somebody else's count, a git one, or one that isn't there.
    assert!(!holds("bob", &writer, &team, "developer").await);
    let repo = owned_repo(ctx, "alice/app").await.uid;
    let git = pat::create(
        ctx,
        &alice.uid,
        "git",
        [(repo, Permission::Owner)].into(),
        Lifetime::Default,
    )
    .await;
    assert!(!holds("alice", &git.unwrap().unwrap().0.uid, &team, "reporter").await);
    assert!(!holds("alice", &Uid::new(), &team, "reporter").await);

    let narrowed = Edit {
        permissions: Some(Permissions {
            packages_in: Some(Within::Listed([other.uid.clone()].into())),
            ..Permissions::from(BTreeSet::from([ApiScope::PackagesWrite]))
        }),
        ..Edit::default()
    };
    let edited = pat::edit(ctx, &alice.uid, everywhere.as_str(), &narrowed, Widening::Refused).await;
    assert!(matches!(edited.unwrap(), EditOutcome::Edited(_)));
    assert!(!holds("alice", &everywhere, &team, "developer").await);
    pat::revoke(ctx, &alice.uid, writer.as_str(), false).await.unwrap();
    assert!(!holds("alice", &writer, &team, "developer").await);

    let backend = ctx.backend();
    let (stored, etag) = PersonalAccessToken::get(backend.as_ref(), &ctx.cipher, reader.as_str())
        .await
        .unwrap();
    let mut expired = stored.unwrap();
    expired.expires_at = Some("2020-01-01T00:00:00Z".to_string());
    let _ = expired
        .put(backend.as_ref(), &ctx.cipher, etag.as_deref())
        .await
        .unwrap();
    assert!(!holds("alice", &reader, &team, "reporter").await);

    // One that can't be read is a fault, and no session either.
    server
        .corrupt(&PersonalAccessToken::COLLECTION.key(bobs.as_str()).unwrap())
        .await;
    let mut body = json!({ "username": "bob", "user_uid": bob.uid, "token": bobs, "owner": { "kind": "group", "uid": team.uid }, "require": "developer" });
    assert_eq!(server.ask(&body).await.0, StatusCode::INTERNAL_SERVER_ERROR);
    for malformed in [json!(""), json!("../x"), json!(7)] {
        body["token"] = malformed;
        assert_eq!(server.ask(&body).await.0, StatusCode::BAD_REQUEST, "{body}");
    }
}

/// A session has no token to tell its account by, and the name may be another's by
/// the time artifacts asks for the last time.
#[tokio::test]
async fn an_account_that_took_the_name_is_not_the_one_that_asked() {
    let server = Server::start().await;
    let ctx = &server.ctx;
    let alice = gitquarry_test_support::account(ctx, "alice", None).await;
    let before = gitquarry_test_support::account(ctx, "bob", None).await;
    let team = group_of(ctx, &alice.uid, "team", None).await;
    let levels = ["guest", "reporter", "developer", "maintainer"];
    set_role(ctx, &team, "bob", Some("maintainer")).await;
    for level in levels {
        let allowed = server.decide_for(("bob", &before.uid), "group", team.uid.as_str(), level);
        assert!(allowed.await, "{level}");
    }

    gitquarry_core::auth::domain::user::delete(ctx, "bob").await.unwrap();
    let after = gitquarry_test_support::account(ctx, "bob", None).await;
    assert_ne!(before.uid, after.uid);
    set_role(ctx, &team, "bob", Some("maintainer")).await;

    for level in levels {
        let team = team.uid.as_str();
        assert!(
            server.decide_for(("bob", &after.uid), "group", team, level).await,
            "{level}"
        );
        assert!(
            !server.decide_for(("bob", &before.uid), "group", team, level).await,
            "{level}"
        );
    }
}

/// A name alone is no identity: nothing may be decided by it.
#[tokio::test]
async fn a_question_without_the_account_s_uid_is_a_400() {
    let server = Server::start().await;
    let alice = gitquarry_test_support::account(&server.ctx, "alice", None).await;
    let mut body = json!({ "username": "alice", "owner": { "kind": "user", "uid": alice.uid }, "require": "guest" });
    assert_eq!(server.ask(&body).await.0, StatusCode::BAD_REQUEST);
    for unusable in [json!(null), json!(""), json!("../x"), json!(7)] {
        body["user_uid"] = unusable;
        assert_eq!(server.ask(&body).await.0, StatusCode::BAD_REQUEST, "{body}");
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
        json!({ "username": "", "user_uid": uid, "owner": { "kind": "user", "uid": uid }, "require": "guest" }),
        json!({ "username": "a/b", "user_uid": uid, "owner": { "kind": "user", "uid": uid }, "require": "guest" }),
        json!({ "username": "alice", "user_uid": uid, "owner": { "kind": "user", "uid": "" }, "require": "guest" }),
        json!({ "username": "alice", "user_uid": uid, "owner": { "kind": "group", "uid": "../x" }, "require": "guest" }),
        json!({ "username": "alice", "user_uid": uid, "owner": { "kind": "repo", "uid": uid }, "require": "guest" }),
        json!({ "username": "alice", "user_uid": uid, "owner": { "kind": "user", "uid": uid }, "require": "admin" }),
        json!({ "username": "alice", "user_uid": uid, "owner": { "kind": "user", "uid": uid } }),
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
    let body = json!({ "username": "mallory", "user_uid": alice.uid, "owner": { "kind": "user", "uid": alice.uid }, "require": "guest" });
    let (status, json) = server.ask(&body).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(json.is_none_or(|j| j.get("ok").is_none()));

    let _ = group::create(&server.ctx, "acme", None, alice.uid.clone(), None, Locale::En)
        .await
        .unwrap()
        .unwrap();
    let acme = server.group("acme").await;
    server.corrupt(&Group::COLLECTION.key("acme").unwrap()).await;
    let body = json!({ "username": "alice", "user_uid": alice.uid, "owner": { "kind": "group", "uid": acme.uid }, "require": "guest" });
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
