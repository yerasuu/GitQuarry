//! `/_api/v1/users…` as a client sees it, through `api::router`: a username
//! is public, an account only to its owner and to an instance admin, the
//! preferences only to their owner, and the admin fields, creating and
//! deleting only to an instance admin holding `admin:write`.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, User};
use gitquarry_core::auth::username_lookups::MISSES_PER_MINUTE;
use gitquarry_core::crypto::CompressionStrategy;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::{Page, account, avatar, avatar_owners, send};
use s3db::Entity;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

struct Env {
    ctx: Arc<AppContext>,
}

impl Env {
    fn new(dir: &Path) -> Env {
        Env {
            ctx: Arc::new(gitquarry_test_support::ctx(dir)),
        }
    }

    async fn user(&self, username: &str, is_admin: bool) -> User {
        let email = format!("{username}@example.com");
        let mut user = account(&self.ctx, username, Some(&email)).await;
        if is_admin {
            user.is_admin = true;
            self.put(&user).await;
        }
        user
    }

    async fn put(&self, user: &User) {
        let (_, etag) = access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, &user.username)
            .await
            .unwrap();
        let _ = access::put_user(self.ctx.backend().as_ref(), &self.ctx.cipher, user, etag.as_deref())
            .await
            .unwrap();
    }

    /// Replaces the stored object at `key` with `bytes`, as they are.
    async fn overwrite(&self, key: &str, bytes: Vec<u8>) {
        let backend = self.ctx.backend();
        let (_, etag) = backend.get(key).await.unwrap();
        let written = backend.put_cas(key, bytes, etag.as_deref()).await.unwrap();
        assert_eq!(written, Cas::Ok);
    }

    async fn stored(&self, username: &str) -> Option<User> {
        access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, username)
            .await
            .unwrap()
            .0
    }

    async fn token(&self, owner: &User, scopes: &[ApiScope]) -> String {
        let grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            ..ApiGrant::default()
        };
        domain::pat::create_api(
            &self.ctx,
            &owner.uid,
            "agent",
            BTreeMap::new(),
            grant,
            Lifetime::Default,
        )
        .await
        .unwrap()
        .unwrap()
        .1
    }

    /// The federation tokens of `carol` that the trail says `alice` revoked with
    /// one of her tokens, sorted.
    async fn audited_revocations(&self) -> Vec<String> {
        let entries = audit::list_recent(&self.ctx.backend(), &self.ctx.cipher).await.unwrap();
        let mut revoked: Vec<_> = entries
            .into_iter()
            .filter(|e| e.action == "federation_token.revoke" && e.actor == "alice")
            .map(|e| {
                assert_eq!(without_token(e.detail.as_deref()), "owner=carol");
                e.target
            })
            .collect();
        revoked.sort();
        revoked
    }

    async fn call(&self, method: Method, uri: &str, secret: &str, body: Option<Value>) -> Page {
        self.call_with(method, uri, secret, body, None).await
    }

    async fn call_with(
        &self,
        method: Method,
        uri: &str,
        secret: &str,
        body: Option<Value>,
        if_match: Option<&str>,
    ) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "gq.example")
            .header(header::AUTHORIZATION, format!("Bearer {secret}"));
        if let Some(tag) = if_match {
            request = request.header(header::IF_MATCH, tag);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        send(&app, request.body(body).unwrap()).await
    }
}

fn json(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap_or_else(|_| panic!("not JSON: {}", page.body))
}

#[track_caller]
fn ok(page: &Page) -> Value {
    assert!(page.status.is_success(), "{} {}", page.status, page.body);
    json(page)
}

#[track_caller]
fn refused(page: &Page, status: StatusCode, code: &str) {
    assert_eq!(page.status, status, "{}", page.body);
    assert_eq!(json(page)["code"], code, "{}", page.body);
}

/// `detail` after the uid of the token that made the write, which has to be there.
#[track_caller]
fn without_token(detail: Option<&str>) -> &str {
    let detail = detail.and_then(|detail| detail.strip_prefix("by=token:"));
    detail.and_then(|detail| detail.get(33..)).expect("no token named")
}

fn user_uri(user: &User) -> String {
    format!("/_api/v1/users/{}", user.uid)
}

#[tokio::test]
async fn an_owner_sees_their_account_and_only_the_username_of_others() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let reader = env.token(&alice, &[ApiScope::AccountRead]).await;

    let page = env.call(Method::GET, &user_uri(&alice), &reader, None).await;
    assert!(page.headers.contains_key(header::ETAG));
    let own = ok(&page);
    assert_eq!(own["uid"], alice.uid.as_str());
    assert_eq!(own["username"], "alice");
    assert_eq!(own["account"]["email"], "alice@example.com");
    assert_eq!(own["account"]["is_admin"], false);
    assert_eq!(own["account"]["preferences"]["theme"], Value::Null);
    for secret in ["password_hash", "totp_secret", "session_epoch", "recovery"] {
        assert!(!page.body.contains(secret), "{}", page.body);
    }

    let other = ok(&env.call(Method::GET, &user_uri(&bob), &reader, None).await);
    assert_eq!(other["username"], "bob");
    assert_eq!(other["account"], Value::Null);

    let found = ok(&env
        .call(Method::GET, "/_api/v1/users?username=bob", &reader, None)
        .await);
    assert_eq!(found["items"][0]["uid"], bob.uid.as_str());
    assert_eq!(found["items"][0]["account"], Value::Null);
    let none = ok(&env
        .call(Method::GET, "/_api/v1/users?username=nobody", &reader, None)
        .await);
    assert_eq!(none["items"], json!([]));
    refused(
        &env.call(Method::GET, "/_api/v1/users?username=a%2Fb", &reader, None)
            .await,
        StatusCode::BAD_REQUEST,
        "invalid_parameter",
    );
    refused(
        &env.call(Method::GET, "/_api/v1/users", &reader, None).await,
        StatusCode::FORBIDDEN,
        "forbidden",
    );

    let missing = env
        .call(Method::GET, &format!("/_api/v1/users/{}", Uid::new()), &reader, None)
        .await;
    refused(&missing, StatusCode::NOT_FOUND, "not_found");
    let malformed = env.call(Method::GET, "/_api/v1/users/not-a-uid", &reader, None).await;
    assert_eq!(malformed.body, missing.body);
}

#[tokio::test]
async fn only_an_admin_with_admin_read_lists_every_account() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let root = env.user("root", true).await;
    let admin = env.token(&root, &[ApiScope::AdminRead]).await;
    let root_account = env.token(&root, &[ApiScope::AccountRead]).await;
    let pretender = env.token(&alice, &[ApiScope::AccountRead, ApiScope::AdminRead]).await;

    let first = ok(&env.call(Method::GET, "/_api/v1/users?limit=2", &admin, None).await);
    let names: Vec<&str> = first["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["username"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["alice", "bob"]);
    assert_eq!(first["items"][1]["account"]["email"], "bob@example.com");
    assert_eq!(first["unreadable"], 0);
    let cursor = first["next_cursor"].as_str().unwrap();
    let rest = ok(&env
        .call(
            Method::GET,
            &format!("/_api/v1/users?limit=2&cursor={cursor}"),
            &admin,
            None,
        )
        .await);
    assert_eq!(rest["items"][0]["username"], "root");
    assert_eq!(rest["next_cursor"], Value::Null);

    for token in [&root_account, &pretender] {
        refused(
            &env.call(Method::GET, "/_api/v1/users", token, None).await,
            StatusCode::FORBIDDEN,
            "forbidden",
        );
        let other = ok(&env.call(Method::GET, &user_uri(&bob), token, None).await);
        assert_eq!(other["account"], Value::Null);
    }
}

#[tokio::test]
async fn preferences_are_changed_only_by_their_owner() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let root = env.user("root", true).await;
    let writer = env.token(&alice, &[ApiScope::AccountWrite]).await;
    let reader = env.token(&alice, &[ApiScope::AccountRead]).await;
    let admin = env.token(&root, &[ApiScope::AdminWrite]).await;
    let prefs = json!({ "theme": "dark", "text_size": "lg", "favorites_public": true });

    let dry = ok(&env
        .call(
            Method::PATCH,
            &format!("{}?dry_run=true", user_uri(&alice)),
            &writer,
            Some(prefs.clone()),
        )
        .await);
    assert_eq!(dry["account"]["preferences"]["theme"], "dark");
    assert_eq!(env.stored("alice").await.unwrap().theme_default, "");

    let changed = ok(&env
        .call(Method::PATCH, &user_uri(&alice), &writer, Some(prefs.clone()))
        .await);
    assert_eq!(changed["account"]["preferences"]["text_size"], "lg");
    let stored = env.stored("alice").await.unwrap();
    assert_eq!(
        (stored.theme_default.as_str(), stored.text_size_default.as_str()),
        ("dark", "lg")
    );
    assert!(stored.favorites_public);

    refused(
        &env.call(
            Method::PATCH,
            &user_uri(&alice),
            &writer,
            Some(json!({ "theme": "neon" })),
        )
        .await,
        StatusCode::BAD_REQUEST,
        "invalid_parameter",
    );
    refused(
        &env.call(
            Method::PATCH,
            &user_uri(&alice),
            &writer,
            Some(json!({ "password": "x" })),
        )
        .await,
        StatusCode::BAD_REQUEST,
        "invalid_parameter",
    );
    refused(
        &env.call(Method::PATCH, &user_uri(&alice), &reader, Some(prefs.clone()))
            .await,
        StatusCode::FORBIDDEN,
        "forbidden",
    );
    refused(
        &env.call(Method::PATCH, &user_uri(&bob), &writer, Some(prefs.clone()))
            .await,
        StatusCode::FORBIDDEN,
        "forbidden",
    );
    refused(
        &env.call(Method::PATCH, &user_uri(&bob), &admin, Some(prefs)).await,
        StatusCode::FORBIDDEN,
        "forbidden",
    );
    assert_eq!(env.stored("bob").await.unwrap().theme_default, "");
}

#[tokio::test]
async fn admin_fields_need_an_instance_admin_holding_admin_write() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let bob = env.user("bob", false).await;
    let root = env.user("root", true).await;
    let escalate = env.token(&alice, &[ApiScope::AccountWrite, ApiScope::AdminWrite]).await;
    let admin = env.token(&root, &[ApiScope::AdminWrite]).await;
    let admin_read = env.token(&root, &[ApiScope::AdminRead, ApiScope::AccountWrite]).await;

    for body in [json!({ "is_admin": true }), json!({ "storage_quota_bytes": 1 })] {
        refused(
            &env.call(Method::PATCH, &user_uri(&alice), &escalate, Some(body.clone()))
                .await,
            StatusCode::FORBIDDEN,
            "forbidden",
        );
        refused(
            &env.call(Method::PATCH, &user_uri(&bob), &admin_read, Some(body)).await,
            StatusCode::FORBIDDEN,
            "forbidden",
        );
    }
    assert!(!env.stored("alice").await.unwrap().is_admin);

    let limited = ok(&env
        .call(
            Method::PATCH,
            &user_uri(&bob),
            &admin,
            Some(json!({ "storage_quota_bytes": 1000 })),
        )
        .await);
    assert_eq!(limited["account"]["storage_quota_bytes"], 1000);
    assert_eq!(env.stored("bob").await.unwrap().storage_quota_bytes, Some(1000));
    ok(&env
        .call(
            Method::PATCH,
            &user_uri(&bob),
            &admin,
            Some(json!({ "storage_quota_bytes": null })),
        )
        .await);
    assert_eq!(env.stored("bob").await.unwrap().storage_quota_bytes, None);

    let stale = env
        .call_with(
            Method::PATCH,
            &user_uri(&bob),
            &admin,
            Some(json!({ "storage_quota_bytes": 5 })),
            Some("\"0123456789abcdef0123456789abcdef\""),
        )
        .await;
    refused(&stale, StatusCode::PRECONDITION_FAILED, "precondition_failed");
    assert_eq!(env.stored("bob").await.unwrap().storage_quota_bytes, None);

    let trail = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    assert!(
        trail
            .iter()
            .any(|e| e.action == "user.set_storage_quota" && e.actor == "root" && e.target == "bob"),
        "{trail:?}"
    );
}

/// The new admin would confirm on the web, as themselves, all that it asks to
/// confirm (#1425, CWE-269).
#[tokio::test]
async fn no_token_changes_who_is_an_instance_admin() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.user("root", true).await;
    let other = env.user("other", true).await;
    let bob = env.user("bob", false).await;
    let scopes = [ApiScope::AdminWrite, ApiScope::AccountWrite];
    let (admin, plain) = (env.token(&root, &scopes).await, env.token(&bob, &scopes).await);

    let users = "/_api/v1/users".to_string();
    for (method, uri, body) in [
        (Method::PATCH, user_uri(&bob), json!({ "is_admin": true })),
        (
            Method::PATCH,
            user_uri(&bob),
            json!({ "is_admin": true, "storage_quota_bytes": 1 }),
        ),
        (Method::PATCH, user_uri(&bob), json!({ "is_admin": 1 })),
        (Method::PATCH, user_uri(&other), json!({ "is_admin": false })),
        (Method::PATCH, user_uri(&root), json!({ "is_admin": false })),
        (
            Method::POST,
            users.clone(),
            json!({ "username": "eve", "is_admin": true }),
        ),
        (Method::POST, users, json!({ "username": "eve", "is_admin": false })),
    ] {
        for uri in [format!("{uri}?dry_run=true"), uri] {
            let page = env.call(method.clone(), &uri, &admin, Some(body.clone())).await;
            refused(&page, StatusCode::FORBIDDEN, "forbidden");
            let hint = json(&page)["hint"].to_string();
            assert!(hint.contains("/_users"), "{method} {uri}: {}", page.body);
        }
    }
    let own = json!({ "is_admin": true, "theme": "dark" });
    let page = env.call(Method::PATCH, &user_uri(&bob), &plain, Some(own)).await;
    refused(&page, StatusCode::FORBIDDEN, "forbidden");

    for (name, is_admin) in [("root", true), ("other", true), ("bob", false)] {
        let user = env.stored(name).await.unwrap();
        assert_eq!((user.is_admin, user.storage_quota_bytes), (is_admin, None), "{name}");
        assert_eq!(user.theme_default, "", "{name}");
    }
    assert!(env.stored("eve").await.is_none());
}

#[tokio::test]
async fn an_admin_creates_and_deletes_users_but_never_themselves() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    let root = env.user("root", true).await;
    let admin = env.token(&root, &[ApiScope::AdminWrite]).await;
    let pretender = env.token(&alice, &[ApiScope::AccountWrite, ApiScope::AdminWrite]).await;
    let carol = json!({ "username": "carol" });

    refused(
        &env.call(Method::POST, "/_api/v1/users", &pretender, Some(carol.clone()))
            .await,
        StatusCode::FORBIDDEN,
        "forbidden",
    );
    let dry = ok(&env
        .call(Method::POST, "/_api/v1/users?dry_run=true", &admin, Some(carol.clone()))
        .await);
    assert_eq!(dry["uid"], Value::Null);
    assert_eq!(dry["username"], "carol");
    assert!(env.stored("carol").await.is_none());

    let page = env
        .call(Method::POST, "/_api/v1/users", &admin, Some(carol.clone()))
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let created = json(&page);
    let uid = created["uid"].as_str().unwrap().to_string();
    assert_eq!(page.location(), format!("/_api/v1/users/{uid}"));
    let stored = env.stored("carol").await.unwrap();
    assert_eq!(stored.uid.as_str(), uid);
    assert!(stored.password_hash.is_none() && !stored.is_admin);

    refused(
        &env.call(Method::POST, "/_api/v1/users", &admin, Some(carol)).await,
        StatusCode::CONFLICT,
        "already_exists",
    );
    refused(
        &env.call(
            Method::POST,
            "/_api/v1/users?dry_run=true",
            &admin,
            Some(json!({ "username": "alice" })),
        )
        .await,
        StatusCode::CONFLICT,
        "already_exists",
    );
    for bad in [
        json!({ "username": "a/b" }),
        json!({ "username": "dave", "password": "s3cret" }),
    ] {
        refused(
            &env.call(Method::POST, "/_api/v1/users", &admin, Some(bad)).await,
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
        );
    }

    let carol_uri = format!("/_api/v1/users/{uid}");
    refused(
        &env.call(Method::DELETE, &carol_uri, &pretender, None).await,
        StatusCode::FORBIDDEN,
        "forbidden",
    );
    avatar(&env.ctx, "carol").await;
    ok(&env
        .call(Method::DELETE, &format!("{carol_uri}?dry_run=true"), &admin, None)
        .await);
    assert!(env.stored("carol").await.is_some());
    assert_eq!(avatar_owners(env.ctx.backend().as_ref()).await, ["carol"]);
    let deleted = ok(&env.call(Method::DELETE, &carol_uri, &admin, None).await);
    assert_eq!(deleted["username"], "carol");
    assert!(env.stored("carol").await.is_none());
    assert!(avatar_owners(env.ctx.backend().as_ref()).await.is_empty());
    refused(
        &env.call(Method::DELETE, &carol_uri, &admin, None).await,
        StatusCode::NOT_FOUND,
        "not_found",
    );
    refused(
        &env.call(Method::DELETE, &user_uri(&root), &admin, None).await,
        StatusCode::FORBIDDEN,
        "forbidden",
    );
    assert!(env.stored("root").await.is_some());

    let own_trail = ok(&env.call(Method::GET, "/_api/v1/tokens/self/audit", &admin, None).await);
    let actions: Vec<&str> = own_trail["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["action"].as_str().unwrap())
        .collect();
    assert_eq!(actions, ["user.delete_user", "user.add_user"]);
}

/// The lookup by name stops answering an account that keeps naming users who
/// don't exist, for existing names too (CWE-204).
#[tokio::test]
async fn looking_up_many_unknown_usernames_is_limited_per_account() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", false).await;
    env.user("bob", false).await;
    let root = env.user("root", true).await;
    let reader = env.token(&alice, &[ApiScope::AccountRead]).await;
    let second = env.token(&alice, &[ApiScope::AccountRead]).await;
    let admin = env.token(&root, &[ApiScope::AccountRead, ApiScope::AdminRead]).await;
    let find = async |name: &str, secret: &str| {
        let uri = format!("/_api/v1/users?username={name}");
        env.call(Method::GET, &uri, secret, None).await
    };
    for i in 0..MISSES_PER_MINUTE {
        assert_eq!(ok(&find("bob", &reader).await)["items"][0]["username"], "bob");
        assert_eq!(ok(&find(&format!("ghost{i}"), &reader).await)["items"], json!([]));
    }
    // A second token is the same account.
    for secret in [&reader, &second] {
        let missing = find("ghost", secret).await;
        refused(&missing, StatusCode::TOO_MANY_REQUESTS, "rate_limited");
        let wait: u64 = missing.headers[header::RETRY_AFTER].to_str().unwrap().parse().unwrap();
        assert!((1..=60).contains(&wait), "{wait}");
        let existing = find("bob", secret).await;
        assert_eq!(existing.status, missing.status);
        assert_eq!(existing.body, missing.body);
    }
    for i in 0..=MISSES_PER_MINUTE {
        ok(&find(&format!("ghost{i}"), &admin).await);
    }
    assert_eq!(ok(&find("bob", &admin).await)["items"][0]["username"], "bob");
}

#[tokio::test]
async fn a_username_that_a_repo_has_is_refused_naming_the_repo() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.user("root", true).await;
    let admin = env.token(&root, &[ApiScope::AdminWrite]).await;
    let created = repo::create(&env.ctx, "carol", None, None, None, Visibility::Private).await;
    assert!(created.unwrap().is_some());

    for uri in ["/_api/v1/users?dry_run=true", "/_api/v1/users"] {
        let page = env
            .call(Method::POST, uri, &admin, Some(json!({ "username": "carol" })))
            .await;
        refused(&page, StatusCode::CONFLICT, "already_exists");
        let message = json(&page)["message"].to_string();
        assert!(message.contains("a repo"), "{uri}: {message}");
    }
}

/// Either would let whoever holds a leaked token into an account that outlives
/// the token (CWE-306).
#[tokio::test]
async fn a_token_creates_no_account_somebody_can_sign_in_to() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.user("root", true).await;
    let admin = env.token(&root, &[ApiScope::AdminWrite]).await;

    for mut body in [
        json!({ "pubkey": gitquarry_test_support::HYBRID_PUBKEY }),
        json!({ "email": "eve@example.com" }),
        json!({ "email": "" }),
        json!({ "pubkey": 1, "email": ["eve@example.com"] }),
    ] {
        body["username"] = json!("eve");
        for uri in ["/_api/v1/users?dry_run=true", "/_api/v1/users"] {
            let page = env.call(Method::POST, uri, &admin, Some(body.clone())).await;
            refused(&page, StatusCode::FORBIDDEN, "forbidden");
            assert!(
                json(&page)["hint"].as_str().unwrap().contains("/_users"),
                "{}",
                page.body
            );
        }
        assert!(env.stored("eve").await.is_none());
    }

    let plain = json!({ "username": "eve" });
    let page = env.call(Method::POST, "/_api/v1/users", &admin, Some(plain)).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let eve = env.stored("eve").await.unwrap();
    assert!(eve.pubkeys.is_empty() && eve.email.is_none() && eve.password_hash.is_none());
}

#[tokio::test]
async fn an_admin_is_told_how_many_users_cannot_be_parsed() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    env.user("alice", false).await;
    env.user("bob", false).await;
    let root = env.user("root", true).await;
    let admin = env.token(&root, &[ApiScope::AdminRead]).await;
    let key = ".conf/users/alice.json";
    let sealed = env
        .ctx
        .cipher
        .seal(key, b"not a user", CompressionStrategy::None)
        .unwrap();
    env.overwrite(key, sealed).await;

    let first = ok(&env.call(Method::GET, "/_api/v1/users?limit=1", &admin, None).await);
    assert_eq!(first["items"][0]["username"], "bob", "{first}");
    assert_eq!(first["unreadable"], 1, "{first}");
    let cursor = first["next_cursor"].as_str().unwrap();
    let uri = format!("/_api/v1/users?limit=1&cursor={cursor}");
    let last = ok(&env.call(Method::GET, &uri, &admin, None).await);
    assert_eq!(last["items"][0]["username"], "root", "{last}");
    assert_eq!(last["unreadable"], 1, "{last}");
    assert_eq!(last["next_cursor"], Value::Null, "{last}");
}

#[tokio::test]
async fn a_user_that_cannot_be_decrypted_fails_the_whole_list() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    env.user("alice", false).await;
    let root = env.user("root", true).await;
    let admin = env.token(&root, &[ApiScope::AdminRead]).await;
    env.overwrite(".conf/users/alice.json", b"garbage".to_vec()).await;

    let page = env.call(Method::GET, "/_api/v1/users", &admin, None).await;

    assert_eq!(page.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", page.body);
}

/// The account is gone, so the audit trail says so, but not all of its data is.
#[tokio::test]
async fn a_deleted_user_whose_avatar_the_bucket_keeps_is_not_answered_as_done() {
    let dir = tempfile::tempdir().unwrap();
    let ctx =
        gitquarry_test_support::undeletable::refusing_deletes(gitquarry_test_support::ctx(dir.path()), "avatars/");
    let env = Env { ctx: Arc::new(ctx) };
    let alice = env.user("alice", true).await;
    let carol = env.user("carol", false).await;
    avatar(&env.ctx, "carol").await;
    let admin = env.token(&alice, &[ApiScope::AdminWrite]).await;

    let page = env.call(Method::DELETE, &user_uri(&carol), &admin, None).await;

    refused(&page, StatusCode::INTERNAL_SERVER_ERROR, "internal");
    let told = json(&page);
    assert!(told["message"].as_str().unwrap().contains("avatar"), "{told}");
    assert!(told["hint"].as_str().unwrap().contains("fsck"), "{told}");
    assert!(env.stored("carol").await.is_none());
    let audited = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    let deleted = |entry: &&audit::AuditEntry| entry.action == "user.delete_user" && entry.target == "carol";
    assert_eq!(audited.iter().filter(deleted).count(), 1);
}

/// A copy of credentials that an earlier version archived can't be purged. The
/// account is gone all the same, and the audit trail has to say who deleted it.
#[tokio::test]
async fn a_deleted_user_is_audited_when_archived_credentials_stay_in_the_bucket() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::undeletable::refusing_deletes(
        gitquarry_test_support::ctx(dir.path()),
        ".conf/users/.history/",
    );
    let env = Env { ctx: Arc::new(ctx) };
    let alice = env.user("alice", true).await;
    let carol = env.user("carol", false).await;
    env.user("old", false).await;
    User::delete(env.ctx.backend().as_ref(), &env.ctx.cipher, "old")
        .await
        .unwrap();
    let admin = env.token(&alice, &[ApiScope::AdminWrite]).await;

    let page = env.call(Method::DELETE, &user_uri(&carol), &admin, None).await;

    refused(&page, StatusCode::INTERNAL_SERVER_ERROR, "internal");
    assert!(env.stored("carol").await.is_none());
    let audited = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    let deleted = |entry: &&audit::AuditEntry| entry.action == "user.delete_user" && entry.target == "carol";
    assert_eq!(audited.iter().filter(deleted).count(), 1, "{audited:?}");
    let told = json(&page);
    assert!(told["message"].as_str().unwrap().contains("credentials"), "{told}");
    assert!(
        told["hint"].as_str().unwrap().contains("--archived-credentials"),
        "{told}"
    );
}

/// The tokens open nothing any more and no retry finds them, so this is the only
/// chance to say who revoked them.
#[tokio::test]
async fn the_tokens_a_failed_deletion_revoked_are_audited() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::undeletable::refusing_deletes(
        gitquarry_test_support::ctx(dir.path()),
        ".conf/users/carol.json",
    );
    let env = Env { ctx: Arc::new(ctx) };
    let alice = env.user("alice", true).await;
    let carol = env.user("carol", false).await;
    let admin = env.token(&alice, &[ApiScope::AdminWrite]).await;
    let mut tokens = Vec::new();
    for owner in ["carol", "carol", "alice"] {
        let repos = std::collections::BTreeSet::from([Uid::new()]);
        let (token, _) = gitquarry_federation::domain::token::create(
            env.ctx.backend().as_ref(),
            &env.ctx.cipher,
            owner,
            "ci",
            repos,
            false,
            None,
        )
        .await
        .unwrap()
        .unwrap();
        tokens.push(token.uid.to_string());
    }

    for _ in 0..2 {
        let page = env.call(Method::DELETE, &user_uri(&carol), &admin, None).await;
        refused(&page, StatusCode::INTERNAL_SERVER_ERROR, "internal");
    }

    assert!(env.stored("carol").await.is_some());
    let entries = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    assert!(!entries.iter().any(|e| e.action == "user.delete_user"), "{entries:?}");
    tokens.pop();
    tokens.sort();
    assert_eq!(env.audited_revocations().await, tokens);
}

/// Federation revokes them, so only its answer can say which.
#[tokio::test]
async fn the_tokens_federation_revoked_for_a_failed_deletion_are_audited() {
    let dir = tempfile::tempdir().unwrap();
    let plain = gitquarry_test_support::ctx(dir.path());
    // Before the tokens: creating the account would revoke them.
    account(&plain, "carol", None).await;
    let backend = plain.backend();
    let mut tokens = Vec::new();
    for _ in 0..3 {
        let repos = std::collections::BTreeSet::from([Uid::new()]);
        let created = gitquarry_federation::domain::token::create(
            backend.as_ref(),
            &plain.cipher,
            "carol",
            "ci",
            repos,
            false,
            None,
        );
        tokens.push(created.await.unwrap().unwrap().0.uid.to_string());
    }
    tokens.sort();
    let kept = tokens.pop().unwrap();
    let mut ctx = gitquarry_test_support::undeletable::refusing_deletes(plain, &format!(".conf/tokens/{kept}"));
    let state = gitquarry_federation::state::FederationState {
        backend: ctx.backend(),
        cipher: Arc::clone(&ctx.cipher),
        ..Arc::unwrap_or_clone(gitquarry_test_support::federation_state(
            &dir.path().join("federation"),
            "http://127.0.0.1:1",
        ))
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    ctx.federation = Some(gitquarry_core::app::FederationLink {
        base_url: format!("http://{}", listener.local_addr().unwrap()),
        internal_token: "unused".to_string(),
        http: gitquarry_wire::ipc::loopback_client().unwrap(),
        peer_transport: gitquarry_core::peer_guard::PeerTransport::SecureOnly,
    });
    let federation = gitquarry_federation::web::router(Arc::new(state));
    tokio::spawn(async move { axum::serve(listener, federation).await.unwrap() });
    let env = Env { ctx: Arc::new(ctx) };
    let alice = env.user("alice", true).await;
    let carol = env.stored("carol").await.unwrap();
    let admin = env.token(&alice, &[ApiScope::AdminWrite]).await;

    for _ in 0..2 {
        let page = env.call(Method::DELETE, &user_uri(&carol), &admin, None).await;
        refused(&page, StatusCode::INTERNAL_SERVER_ERROR, "internal");
    }

    assert!(env.stored("carol").await.is_some());
    assert_eq!(env.audited_revocations().await, tokens);
}

/// The tokens are of an earlier `carol`, whose deletion left them.
#[tokio::test]
async fn the_tokens_an_undone_creation_revoked_are_audited() {
    let dir = tempfile::tempdir().unwrap();
    let calm = Env::new(dir.path());
    let alice = calm.user("alice", true).await;
    let admin = calm.token(&alice, &[ApiScope::AdminWrite]).await;
    let repos = std::collections::BTreeSet::from([Uid::new()]);
    let backend = calm.ctx.backend();
    let (token, _) = gitquarry_federation::domain::token::create(
        backend.as_ref(),
        &calm.ctx.cipher,
        "carol",
        "ci",
        repos,
        false,
        None,
    )
    .await
    .unwrap()
    .unwrap();
    let env = Env {
        ctx: Arc::new(gitquarry_test_support::name_taken_meanwhile(
            Arc::clone(&calm.ctx),
            "carol",
            &dir.path().join("other"),
        )),
    };

    let body = json!({ "username": "carol" });
    let page = env.call(Method::POST, "/_api/v1/users", &admin, Some(body)).await;

    assert!(page.status.is_client_error(), "{} {}", page.status, page.body);
    assert!(env.stored("carol").await.is_none());
    assert_eq!(env.audited_revocations().await, [token.uid.to_string()]);
    let entries = audit::list_recent(&backend, &env.ctx.cipher).await.unwrap();
    assert!(!entries.iter().any(|e| e.action == "user.add_user"), "{entries:?}");
}

#[tokio::test]
async fn the_tokens_revoked_before_a_creation_are_audited() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.user("alice", true).await;
    let admin = env.token(&alice, &[ApiScope::AdminWrite]).await;
    let backend = env.ctx.backend();
    let repos = std::collections::BTreeSet::from([Uid::new()]);
    let left = gitquarry_federation::domain::token::create(
        backend.as_ref(),
        &env.ctx.cipher,
        "carol",
        "ci",
        repos,
        false,
        None,
    );
    let (token, _) = left.await.unwrap().unwrap();

    let body = json!({ "username": "carol" });
    let page = env.call(Method::POST, "/_api/v1/users", &admin, Some(body)).await;

    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(env.audited_revocations().await, [token.uid.to_string()]);
}

/// What the trail says of federation tokens once `alice` has asked to create
/// `dave` and to delete `carol`, and the federation of `ctx` let neither go ahead.
async fn trail_of_refused_changes(ctx: AppContext) -> Vec<String> {
    let env = Env { ctx: Arc::new(ctx) };
    let alice = env.user("alice", true).await;
    let carol = env.user("carol", false).await;
    let admin = env.token(&alice, &[ApiScope::AdminWrite]).await;

    let body = json!({ "username": "dave" });
    let created = env.call(Method::POST, "/_api/v1/users", &admin, Some(body)).await;
    let deleted = env.call(Method::DELETE, &user_uri(&carol), &admin, None).await;

    for page in [created, deleted] {
        refused(&page, StatusCode::INTERNAL_SERVER_ERROR, "internal");
    }
    assert!(env.stored("dave").await.is_none());
    assert!(env.stored("carol").await.is_some());
    let entries = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    let mut trail: Vec<_> = entries
        .into_iter()
        .filter(|e| e.action.starts_with("federation_token."))
        .map(|e| {
            format!(
                "{} {} {} {}",
                e.actor,
                e.action,
                e.target,
                without_token(e.detail.as_deref())
            )
        })
        .collect();
    trail.sort();
    trail
}

const UNCONFIRMED: [&str; 2] = [
    "alice federation_token.unconfirmed carol action=revoke, owner=carol, no answer from federation",
    "alice federation_token.unconfirmed dave action=revoke, owner=dave, no answer from federation",
];

/// The tokens may be revoked all the same, and only federation's log says so (#1334).
#[tokio::test]
async fn a_revocation_federation_never_answers_is_audited_as_unconfirmed() {
    let dir = tempfile::tempdir().unwrap();
    let mute = axum::Router::new().fallback(std::future::pending::<()>);
    let ctx = gitquarry_test_support::federation_served_by(gitquarry_test_support::ctx(dir.path()), mute).await;

    assert_eq!(trail_of_refused_changes(ctx).await, UNCONFIRMED);
}

/// A 200 means they are all revoked and a 500 that some may be; neither says which.
#[tokio::test]
async fn a_revocation_whose_answer_names_no_tokens_is_audited_as_unconfirmed() {
    for status in [StatusCode::OK, StatusCode::INTERNAL_SERVER_ERROR] {
        let dir = tempfile::tempdir().unwrap();
        let garbled = axum::Router::new().fallback(move || async move { (status, "not JSON") });
        let ctx = gitquarry_test_support::federation_served_by(gitquarry_test_support::ctx(dir.path()), garbled).await;

        assert_eq!(trail_of_refused_changes(ctx).await, UNCONFIRMED, "{status}");
    }
}

#[tokio::test]
async fn a_revocation_federation_never_started_is_not_audited() {
    let dir = tempfile::tempdir().unwrap();
    let refusing = axum::Router::new().fallback(|| async { (StatusCode::UNAUTHORIZED, "bad signature") });
    let ctx = gitquarry_test_support::federation_served_by(gitquarry_test_support::ctx(dir.path()), refusing).await;
    assert_eq!(trail_of_refused_changes(ctx).await, Vec::<String>::new());

    let dir = tempfile::tempdir().unwrap();
    // Its federation is on a port nothing listens on.
    let unreachable = gitquarry_test_support::lab_peers(dir.path());
    assert_eq!(trail_of_refused_changes(unreachable).await, Vec::<String>::new());
}

/// Deleting a user and taking the name again would hand over their private
/// repos (#1418).
#[tokio::test]
async fn a_token_does_not_reach_a_users_repos_by_recreating_them() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.user("root", true).await;
    let carol = env.user("carol", false).await;
    let admin = env.token(&root, &[ApiScope::AdminWrite]).await;
    let owner = Some(OwnerRef::User(carol.uid.clone()));
    let secret = repo::create(&env.ctx, "carol/secret", None, owner, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    ok(&env.call(Method::DELETE, &user_uri(&carol), &admin, None).await);

    for (uri, body) in [
        ("/_api/v1/users", json!({ "username": "carol" })),
        ("/_api/v1/groups", json!({ "name": "carol" })),
    ] {
        for uri in [format!("{uri}?dry_run=true"), uri.to_string()] {
            let page = env.call(Method::POST, &uri, &admin, Some(body.clone())).await;
            refused(&page, StatusCode::CONFLICT, "already_exists");
            let message = json(&page)["message"].to_string();
            assert!(message.contains("left repos under `carol`"), "{uri}: {message}");
        }
    }
    assert!(env.stored("carol").await.is_none());
    let (config, _etag) = secret.remote.get_repo_config().await.unwrap();
    assert_eq!(config.full_name, "carol/secret");
    assert!(config.deleted_at.is_none());
}

/// A write with a stolen token must not read as its owner's own (#1419, CWE-778).
#[tokio::test]
async fn the_audit_trail_names_the_token_behind_each_write_once() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.user("root", true).await;
    let bob = env.user("bob", false).await;
    let scopes = [ApiScope::AdminWrite, ApiScope::AccountWrite];
    let admin = env.token(&root, &scopes).await;
    let other = env.token(&root, &[ApiScope::AccountRead]).await;
    let uid_of = async |secret: &str| {
        let me = ok(&env.call(Method::GET, "/_api/v1/whoami", secret, None).await);
        me["token"]["uid"].as_str().unwrap().to_string()
    };
    let (by, other) = (format!("by=token:{}", uid_of(&admin).await), uid_of(&other).await);

    let other_uri = format!("/_api/v1/tokens/{other}");
    for (method, uri, body) in [
        (Method::POST, "/_api/v1/users", Some(json!({ "username": "carol" }))),
        (
            Method::PATCH,
            &user_uri(&bob),
            Some(json!({ "storage_quota_bytes": 1 })),
        ),
        (Method::PATCH, &user_uri(&root), Some(json!({ "theme": "dark" }))),
        (Method::DELETE, &user_uri(&bob), None),
        (Method::POST, "/_api/v1/groups", Some(json!({ "name": "acme" }))),
        (Method::PATCH, &other_uri, Some(json!({ "label": "by=token:forged" }))),
        (Method::DELETE, &other_uri, None),
        (Method::POST, "/_api/v1/tokens/self/renew", Some(json!({ "days": 5 }))),
        (Method::DELETE, "/_api/v1/tokens/self", None),
    ] {
        ok(&env.call(method, uri, &admin, body).await);
    }

    let mut entries = audit::list_recent(&env.ctx.backend(), &env.ctx.cipher).await.unwrap();
    entries.sort_by(|a, b| a.action.cmp(&b.action));
    let actions: Vec<&str> = entries.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "group.add_group",
            "pat.edit",
            "pat.renew",
            "pat.revoke",
            "pat.revoke",
            "user.add_user",
            "user.delete_user",
            "user.set_preferences",
            "user.set_storage_quota",
        ]
    );
    for entry in &entries {
        assert_eq!(entry.actor, "root");
        let detail = entry.detail.as_deref().unwrap_or_default();
        assert_eq!(detail.matches(&by).count(), 1, "{entry:?}");
        // What a client wrote comes after it.
        assert_eq!(detail.find("by=token:"), detail.find(&by), "{entry:?}");
    }
}
