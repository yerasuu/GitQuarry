//! `/_api/v1/repos…` and `/_api/v1/forks/…` as a client sees them, through
//! `api::router`: listing, viewing, creating, forking and updating repos
//! with the token's scopes and per-repo ceilings applied.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::idempotency;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, User};
use gitquarry_core::storage::entities::{RepoConfig, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, account, send};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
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

    async fn admin(&self, username: &str) -> User {
        gitquarry_test_support::user(&self.ctx, username, true).await;
        access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, username)
            .await
            .unwrap()
            .0
            .unwrap()
    }

    async fn repo(&self, full_name: &str, visibility: Visibility) -> Uid {
        gitquarry_core::domain::repo::create(
            &self.ctx,
            full_name,
            None,
            None,
            Some("the description".to_string()),
            visibility,
        )
        .await
        .unwrap()
        .unwrap()
        .uid
    }

    /// An API token of `owner`'s holding `scopes` over `repos`, as a bearer
    /// header value.
    async fn token(&self, owner: &Uid, scopes: &[ApiScope], repos: BTreeMap<Uid, Permission>) -> String {
        let grant = ApiGrant {
            scopes: scopes.iter().copied().collect::<BTreeSet<_>>(),
            paths: BTreeMap::new(),
        };
        let secret = domain::pat::create_api(&self.ctx, owner, "agent", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap()
            .1;
        format!("Bearer {secret}")
    }

    async fn call(&self, method: Method, uri: &str, bearer: &str, body: Option<&str>, key: Option<&str>) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "gq.example:8080")
            .header(header::AUTHORIZATION, bearer);
        if let Some(key) = key {
            request = request.header(idempotency::HEADER, key);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        send(&app, request.body(body).unwrap()).await
    }

    async fn get(&self, uri: &str, bearer: &str) -> Page {
        self.call(Method::GET, uri, bearer, None, None).await
    }

    async fn exists(&self, full_name: &str) -> bool {
        self.ctx.resolve_repo(full_name).await.unwrap().is_some()
    }

    /// One repo in `namespace` for a token to name: a token with repo
    /// scopes names at least one, even when it is only used to create.
    async fn seed(&self, namespace: &str) -> BTreeMap<Uid, Permission> {
        let uid = self.repo(&format!("{namespace}/seed"), Visibility::Private).await;
        BTreeMap::from([(uid, Permission::Owner)])
    }

    async fn stored(&self, full_name: &str) -> RepoConfig {
        let resolved = self.ctx.resolve_repo(full_name).await.unwrap().unwrap();
        resolved.remote.get_repo_config().await.unwrap().0
    }

    async fn grant(&self, repo: &Uid, username: &str, permission: Permission) {
        gitquarry_core::domain::repo::set_permission(&self.ctx, repo, username, Some(permission), Locale::En)
            .await
            .unwrap();
    }
}

fn json(page: &Page) -> Value {
    assert_eq!(page.headers[header::CONTENT_TYPE], "application/json", "{}", page.body);
    serde_json::from_str(&page.body).unwrap()
}

fn code(page: &Page) -> String {
    json(page)["code"].as_str().unwrap().to_string()
}

const READ: &[ApiScope] = &[ApiScope::RepoRead];
const WRITE: &[ApiScope] = &[ApiScope::RepoWrite];
const ADMIN: &[ApiScope] = &[ApiScope::RepoAdmin];

#[tokio::test]
async fn view_answers_the_repo_with_the_tokens_permission_and_urls() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    let proj = env.repo("alice/proj", Visibility::Private).await;
    let bearer = env
        .token(&alice.uid, WRITE, BTreeMap::from([(proj.clone(), Permission::Owner)]))
        .await;

    let page = env.get("/_api/v1/repos/alice/proj", &bearer).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = json(&page);
    assert_eq!(body["uid"], proj.as_str());
    assert_eq!(body["full_name"], "alice/proj");
    assert_eq!(body["namespace"], "alice");
    assert_eq!(body["name"], "proj");
    assert_eq!(body["description"], "the description");
    assert_eq!(body["visibility"], "private");
    assert_eq!(body["archived"], false);
    assert_eq!(body["default_branch"], Value::Null);
    // alice owns it, the scope caps the token at developer.
    assert_eq!(body["permission"], "developer");
    assert_eq!(body["urls"]["web"], "http://gq.example:8080/alice/proj");
    assert_eq!(body["urls"]["clone_http"], "http://gq.example:8080/alice/proj");
    assert!(
        body["urls"]["clone_ssh"]
            .as_str()
            .unwrap()
            .starts_with("ssh://gq.example:"),
        "{body}"
    );
}

#[tokio::test]
async fn a_repo_the_token_does_not_name_is_not_found_like_a_missing_one() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    let proj = env.repo("alice/proj", Visibility::Public).await;
    env.repo("alice/other", Visibility::Public).await;
    let bearer = env
        .token(&alice.uid, READ, BTreeMap::from([(proj, Permission::Owner)]))
        .await;

    for uri in ["/_api/v1/repos/alice/other", "/_api/v1/repos/alice/missing"] {
        let page = env.get(uri, &bearer).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(code(&page), "not_found", "{uri}");
    }
    let page = env.get("/_api/v1/repos/alice/..%2Fetc", &bearer).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST);
    assert_eq!(code(&page), "invalid_parameter");
}

#[tokio::test]
async fn list_pages_through_the_named_repos_and_filters_by_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    account(&env.ctx, "bob", None).await;
    let mut repos = BTreeMap::new();
    for name in ["alice/a", "alice/b", "alice/c"] {
        repos.insert(env.repo(name, Visibility::Private).await, Permission::Reporter);
    }
    // Named by the token, but alice holds nothing on bob's private repo.
    repos.insert(env.repo("bob/secret", Visibility::Private).await, Permission::Reporter);
    env.repo("alice/unnamed", Visibility::Public).await;
    let bearer = env.token(&alice.uid, READ, repos).await;

    let mut seen = Vec::new();
    let mut uri = "/_api/v1/repos?limit=2".to_string();
    loop {
        let page = env.get(&uri, &bearer).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let body = json(&page);
        for item in body["items"].as_array().unwrap() {
            assert_eq!(item["permission"], "reporter");
            seen.push(item["full_name"].as_str().unwrap().to_string());
        }
        match body["next_cursor"].as_str() {
            Some(cursor) => uri = format!("/_api/v1/repos?limit=2&cursor={cursor}"),
            None => break,
        }
    }
    seen.sort();
    assert_eq!(seen, ["alice/a", "alice/b", "alice/c"]);

    let page = env.get("/_api/v1/repos?namespace=bob", &bearer).await;
    assert_eq!(json(&page)["items"], Value::Array(Vec::new()));
    let page = env.get("/_api/v1/repos?namespace=..", &bearer).await;
    assert_eq!(code(&page), "invalid_parameter");
}

#[tokio::test]
async fn a_list_cursor_is_bound_to_its_namespace_filter() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    let mut repos = BTreeMap::new();
    for name in ["alice/a", "alice/b"] {
        repos.insert(env.repo(name, Visibility::Private).await, Permission::Reporter);
    }
    let bearer = env.token(&alice.uid, READ, repos).await;

    let first = json(&env.get("/_api/v1/repos?limit=1", &bearer).await);
    let cursor = first["next_cursor"].as_str().unwrap();
    let page = env
        .get(
            &format!("/_api/v1/repos?limit=1&namespace=alice&cursor={cursor}"),
            &bearer,
        )
        .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST);
    assert_eq!(code(&page), "invalid_cursor");
}

#[tokio::test]
async fn an_admin_token_with_repo_admin_creates_a_repo() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let bearer = env.token(&root.uid, ADMIN, env.seed("root").await).await;
    let body = r#"{"name":"New Tool","description":"made by an agent"}"#;

    let dry = env
        .call(Method::POST, "/_api/v1/repos?dry_run=true", &bearer, Some(body), None)
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    assert_eq!(json(&dry)["uid"], Value::Null);
    assert_eq!(json(&dry)["full_name"], "root/New-Tool");
    assert!(!env.exists("root/New-Tool").await, "a dry run creates nothing");

    let page = env
        .call(Method::POST, "/_api/v1/repos", &bearer, Some(body), None)
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(page.headers[header::LOCATION], "/_api/v1/repos/root/New-Tool");
    let created = json(&page);
    assert_eq!(created["display_name"], "New Tool");
    assert_eq!(created["description"], "made by an agent");
    assert_eq!(created["visibility"], "private");
    assert_eq!(created["permission"], Value::Null);
    let resolved = env.ctx.resolve_repo("root/New-Tool").await.unwrap().unwrap();
    assert_eq!(created["uid"], resolved.uid.as_str());

    let again = env
        .call(Method::POST, "/_api/v1/repos", &bearer, Some(body), None)
        .await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    assert_eq!(code(&again), "already_exists");
}

#[tokio::test]
async fn a_retried_create_with_the_same_key_creates_one_repo() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let bearer = env.token(&root.uid, ADMIN, env.seed("root").await).await;
    let body = r#"{"name":"once","visibility":"public"}"#;

    let first = env
        .call(Method::POST, "/_api/v1/repos", &bearer, Some(body), Some("k-1"))
        .await;
    let second = env
        .call(Method::POST, "/_api/v1/repos", &bearer, Some(body), Some("k-1"))
        .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.body);
    assert_eq!(second.status, StatusCode::CREATED, "{}", second.body);
    assert_eq!(second.headers[idempotency::REPLAYED_HEADER], "true");
    assert_eq!(json(&first)["uid"], json(&second)["uid"]);
    assert_eq!(json(&first)["visibility"], "public");
}

#[tokio::test]
async fn creating_needs_an_admin_owner_and_the_repo_admin_scope() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let alice = account(&env.ctx, "alice", None).await;
    let body = r#"{"name":"x"}"#;

    for bearer in [
        env.token(&alice.uid, ADMIN, env.seed("alice").await).await,
        env.token(&root.uid, WRITE, env.seed("root").await).await,
    ] {
        let page = env
            .call(Method::POST, "/_api/v1/repos", &bearer, Some(body), None)
            .await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
        assert_eq!(code(&page), "forbidden");
    }
    assert!(!env.exists("alice/x").await);
    assert!(!env.exists("root/x").await);
}

#[tokio::test]
async fn a_create_with_a_bad_body_is_an_invalid_parameter() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let bearer = env.token(&root.uid, ADMIN, env.seed("root").await).await;

    for body in [
        "not json",
        r#"{"name":"x","visibilty":"public"}"#,
        r#"{"name":"x","visibility":"secret"}"#,
        r#"{"name":"!!!"}"#,
        r#"{"name":"x","namespace":"nobody"}"#,
        r#"{"name":"x","description":"line\nbreak"}"#,
    ] {
        let page = env
            .call(Method::POST, "/_api/v1/repos", &bearer, Some(body), None)
            .await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{body}: {}", page.body);
        assert_eq!(code(&page), "invalid_parameter", "{body}");
    }
}

#[tokio::test]
async fn a_fork_copies_a_readable_repo_into_the_owners_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    account(&env.ctx, "bob", None).await;
    let source = env.repo("bob/lib", Visibility::Public).await;
    env.grant(&source, "alice", Permission::Reporter).await;
    let bearer = env
        .token(
            &alice.uid,
            WRITE,
            BTreeMap::from([(source.clone(), Permission::Reporter)]),
        )
        .await;

    let dry = env
        .call(Method::POST, "/_api/v1/forks/bob/lib?dry_run=true", &bearer, None, None)
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    assert_eq!(json(&dry)["full_name"], "alice/lib");
    assert!(!env.exists("alice/lib").await, "a dry run forks nothing");

    let page = env
        .call(Method::POST, "/_api/v1/forks/bob/lib", &bearer, None, None)
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let body = json(&page);
    assert_eq!(body["full_name"], "alice/lib");
    assert_eq!(body["description"], "the description");
    assert_eq!(body["visibility"], "public");
    assert_eq!(env.stored("alice/lib").await.forked_from, Some(source));

    let named = env
        .call(
            Method::POST,
            "/_api/v1/forks/bob/lib",
            &bearer,
            Some(r#"{"name":"lib two"}"#),
            None,
        )
        .await;
    assert_eq!(named.status, StatusCode::CREATED, "{}", named.body);
    assert_eq!(json(&named)["full_name"], "alice/lib-two");

    let again = env
        .call(Method::POST, "/_api/v1/forks/bob/lib", &bearer, None, None)
        .await;
    assert_eq!(code(&again), "already_exists");
}

#[tokio::test]
async fn a_fork_is_refused_into_someone_elses_namespace_or_without_repo_write() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    account(&env.ctx, "bob", None).await;
    let source = env.repo("bob/lib", Visibility::Public).await;
    env.grant(&source, "alice", Permission::Reporter).await;
    let scopes = BTreeMap::from([(source, Permission::Owner)]);

    let writer = env.token(&alice.uid, WRITE, scopes.clone()).await;
    let page = env
        .call(
            Method::POST,
            "/_api/v1/forks/bob/lib",
            &writer,
            Some(r#"{"namespace":"bob"}"#),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);

    let reader = env.token(&alice.uid, READ, scopes).await;
    let page = env
        .call(Method::POST, "/_api/v1/forks/bob/lib", &reader, None, None)
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert!(!env.exists("alice/lib").await);
}

#[tokio::test]
async fn update_changes_only_the_given_settings() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    let proj = env.repo("alice/proj", Visibility::Private).await;
    let bearer = env
        .token(&alice.uid, ADMIN, BTreeMap::from([(proj, Permission::Owner)]))
        .await;

    let dry = env
        .call(
            Method::PATCH,
            "/_api/v1/repos/alice/proj?dry_run=true",
            &bearer,
            Some(r#"{"archived":true}"#),
            None,
        )
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    assert_eq!(json(&dry)["archived"], true);
    assert!(!env.stored("alice/proj").await.archived, "a dry run changes nothing");

    let page = env
        .call(
            Method::PATCH,
            "/_api/v1/repos/alice/proj",
            &bearer,
            Some(r#"{"visibility":"unlisted","archived":true}"#),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["visibility"], "unlisted");
    let config = env.stored("alice/proj").await;
    assert_eq!(config.visibility, Visibility::Unlisted);
    assert!(config.archived);
    assert_eq!(config.description.as_deref(), Some("the description"));

    let cleared = env
        .call(
            Method::PATCH,
            "/_api/v1/repos/alice/proj",
            &bearer,
            Some(r#"{"description":""}"#),
            None,
        )
        .await;
    assert_eq!(json(&cleared)["description"], Value::Null);
    assert_eq!(env.stored("alice/proj").await.description, None);
}

#[tokio::test]
async fn update_needs_the_settings_tier_which_repo_write_does_not_reach() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    let proj = env.repo("alice/proj", Visibility::Private).await;
    let bearer = env
        .token(&alice.uid, WRITE, BTreeMap::from([(proj, Permission::Owner)]))
        .await;

    let page = env
        .call(
            Method::PATCH,
            "/_api/v1/repos/alice/proj",
            &bearer,
            Some(r#"{"archived":true}"#),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(code(&page), "forbidden");

    let page = env
        .call(Method::DELETE, "/_api/v1/repos/alice/proj", &bearer, None, None)
        .await;
    assert_eq!(page.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(code(&page), "method_not_allowed");
}

/// Rewrites the stored config's stamps directly: `put_repo_config` would
/// stamp `updated_at` with the current time.
async fn set_stamps(env: &Env, full_name: &str, created_at: Option<u64>, updated_at: Option<u64>) {
    let resolved = env.ctx.resolve_repo(full_name).await.unwrap().unwrap();
    let (current, etag) = resolved.remote.get_repo_config().await.unwrap();
    let config = RepoConfig {
        created_at,
        updated_at,
        ..current
    };
    let key = format!("repos/{}/.conf/config.json", resolved.uid.as_str());
    s3db::payload::put_json(
        env.ctx.backend().as_ref(),
        &key,
        &config,
        etag.as_deref(),
        &env.ctx.cipher,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn repo_bodies_carry_the_stored_stamps_as_rfc3339_or_null() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let bearer = env.token(&root.uid, ADMIN, env.seed("root").await).await;

    let page = env
        .call(
            Method::POST,
            "/_api/v1/repos",
            &bearer,
            Some(r#"{"name":"stamped"}"#),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let stored = env.stored("root/stamped").await;
    let stamp = |secs: Option<u64>| gitquarry_wire::time::format_unix_secs(secs.unwrap());
    assert_eq!(json(&page)["created_at"], stamp(stored.created_at));
    assert_eq!(json(&page)["updated_at"], stamp(stored.updated_at));

    set_stamps(&env, "root/seed", None, None).await;
    let old = env.get("/_api/v1/repos/root/seed", &bearer).await;
    assert_eq!(old.status, StatusCode::OK, "{}", old.body);
    assert_eq!(json(&old)["created_at"], Value::Null);
    assert_eq!(json(&old)["updated_at"], Value::Null);

    set_stamps(&env, "root/seed", Some(1_000_000_000), Some(1_000_000_000)).await;
    let patched = env
        .call(
            Method::PATCH,
            "/_api/v1/repos/root/seed",
            &bearer,
            Some(r#"{"description":"touched"}"#),
            None,
        )
        .await;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.body);
    assert_eq!(json(&patched)["created_at"], "2001-09-09T01:46:40Z");
    let stored = env.stored("root/seed").await;
    assert!(stored.updated_at.unwrap() > 1_000_000_000);
    assert_eq!(json(&patched)["updated_at"], stamp(stored.updated_at));
}
