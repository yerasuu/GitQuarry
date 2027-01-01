//! `/_api/v1/repos…` as a client sees them, through `api::router`:
//! listing, resolving, viewing, creating, forking and updating repos by uid
//! with the token's scopes and per-repo ceilings applied.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::idempotency;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::{Lifetime, RoleTokens};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, User};
use gitquarry_core::auth::token_permissions::{CreateIn, Level, Subject};
use gitquarry_core::storage::entities::{OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, settings};
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{Page, account, send, stored_by_names};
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
        self.confined_token(owner, scopes, repos, BTreeMap::new()).await
    }

    async fn confined_token(
        &self,
        owner: &Uid,
        scopes: &[ApiScope],
        repos: BTreeMap<Uid, Permission>,
        paths: BTreeMap<Uid, BTreeSet<String>>,
    ) -> String {
        let grant = ApiGrant {
            scopes: scopes.iter().copied().collect::<BTreeSet<_>>(),
            paths,
            ..ApiGrant::default()
        };
        let secret = domain::pat::create_api(&self.ctx, owner, "agent", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap()
            .1;
        format!("Bearer {secret}")
    }

    async fn call(&self, method: Method, uri: &str, bearer: &str, body: Option<&str>, key: Option<&str>) -> Page {
        self.call_if(method, uri, bearer, body, key, None).await
    }

    async fn call_if(
        &self,
        method: Method,
        uri: &str,
        bearer: &str,
        body: Option<&str>,
        key: Option<&str>,
        if_match: Option<&str>,
    ) -> Page {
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
        if let Some(tag) = if_match {
            request = request.header(header::IF_MATCH, tag);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        send(&app, request.body(body).unwrap()).await
    }

    async fn get(&self, uri: &str, bearer: &str) -> Page {
        self.call(Method::GET, uri, bearer, None, None).await
    }

    async fn uid(&self, full_name: &str) -> Uid {
        self.ctx.resolve_repo(full_name).await.unwrap().unwrap().uid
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
        let _ = gitquarry_core::domain::repo::set_permission(&self.ctx, repo, username, Some(permission), Locale::En)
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

fn repo_uri(uid: &Uid) -> String {
    format!("/_api/v1/repos/{uid}")
}

fn fork_uri(uid: &Uid) -> String {
    format!("/_api/v1/repos/{uid}/forks")
}

fn etag(page: &Page) -> String {
    page.headers[header::ETAG].to_str().unwrap().to_string()
}

const READ: &[ApiScope] = &[ApiScope::RepoRead];
const WRITE: &[ApiScope] = &[ApiScope::RepoWrite];
const ADMIN: &[ApiScope] = &[ApiScope::RepoAdmin];

#[tokio::test]
async fn view_answers_the_repo_by_uid_in_the_resource_envelope() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    let proj = env.repo("alice/proj", Visibility::Private).await;
    let bearer = env
        .token(&alice.uid, WRITE, BTreeMap::from([(proj.clone(), Permission::Owner)]))
        .await;

    let page = env.get(&repo_uri(&proj), &bearer).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = json(&page);
    let at: Vec<usize> = [
        "uid",
        "url",
        "created_at",
        "updated_at",
        "permission",
        "can",
        "full_name",
    ]
    .iter()
    .map(|key| page.body.find(&format!("\"{key}\":")).unwrap())
    .collect();
    assert_eq!(at[0], 1, "{}", page.body);
    assert!(at.is_sorted(), "the envelope comes first, in order: {}", page.body);
    assert_eq!(body["uid"], proj.as_str());
    assert_eq!(body["url"], format!("http://gq.example:8080/_api/v1/repos/{proj}"));
    let stored = env.stored("alice/proj").await;
    let stamp = |secs: Option<u64>| secs.map(gitquarry_wire::time::format_unix_secs);
    assert_eq!(body["created_at"], serde_json::json!(stamp(stored.created_at)));
    assert_eq!(body["updated_at"], serde_json::json!(stamp(stored.updated_at)));
    assert!(body["created_at"].is_string(), "{}", page.body);
    assert_eq!(body["can"], serde_json::json!(["read", "write"]));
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
async fn every_repo_the_token_cannot_see_answers_the_same_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    account(&env.ctx, "bob", None).await;
    let proj = env.repo("alice/proj", Visibility::Public).await;
    let other = env.repo("alice/other", Visibility::Public).await;
    // Named by the token, but alice holds nothing on bob's private repo.
    let secret = env.repo("bob/secret", Visibility::Private).await;
    let gone = env.repo("alice/gone", Visibility::Public).await;
    let resolved = env.ctx.resolve_repo("alice/gone").await.unwrap().unwrap();
    gitquarry_core::domain::repo::delete(&env.ctx, &resolved, "alice/gone")
        .await
        .unwrap();
    let bearer = env
        .token(
            &alice.uid,
            READ,
            BTreeMap::from([
                (proj, Permission::Owner),
                (secret.clone(), Permission::Owner),
                (gone.clone(), Permission::Owner),
            ]),
        )
        .await;

    let missing = Uid::new();
    let pages = [
        env.get(&repo_uri(&other), &bearer).await,
        env.get(&repo_uri(&missing), &bearer).await,
        env.get(&repo_uri(&secret), &bearer).await,
        env.get(&repo_uri(&gone), &bearer).await,
        env.get("/_api/v1/repos/not-a-uid", &bearer).await,
        env.get(&format!("/_api/v1/repos/{}", other.as_str().to_uppercase()), &bearer)
            .await,
        env.get("/_api/v1/repos/..%2Fetc", &bearer).await,
        env.call(Method::POST, &fork_uri(&other), &bearer, None, None).await,
        env.call(Method::POST, "/_api/v1/repos/not-a-uid/forks", &bearer, None, None)
            .await,
    ];
    for page in &pages {
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
        assert_eq!(page.body, pages[0].body, "every unseen repo answers the same body");
    }
    assert_eq!(code(&pages[0]), "not_found");
}

#[tokio::test]
async fn the_routes_by_name_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    let proj = env.repo("alice/proj", Visibility::Public).await;
    let bearer = env
        .token(&alice.uid, ADMIN, BTreeMap::from([(proj, Permission::Owner)]))
        .await;

    for (method, uri) in [
        (Method::GET, "/_api/v1/repos/alice/proj"),
        (Method::PATCH, "/_api/v1/repos/alice/proj"),
        (Method::POST, "/_api/v1/forks/alice/proj"),
    ] {
        let page = env.call(method, uri, &bearer, Some("{}"), None).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(code(&page), "not_found", "{uri}");
    }
    assert!(env.exists("alice/proj").await);
}

#[tokio::test]
async fn full_name_resolves_a_readable_repo_to_its_uid_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    account(&env.ctx, "bob", None).await;
    let proj = env.repo("alice/proj", Visibility::Private).await;
    let near = env.repo("alice/proj2", Visibility::Private).await;
    let secret = env.repo("bob/secret", Visibility::Private).await;
    env.repo("alice/unnamed", Visibility::Public).await;
    let bearer = env
        .token(
            &alice.uid,
            READ,
            BTreeMap::from([
                (proj.clone(), Permission::Reporter),
                (near, Permission::Reporter),
                (secret, Permission::Reporter),
            ]),
        )
        .await;

    let page = env.get("/_api/v1/repos?full_name=alice/proj", &bearer).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = json(&page);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{body}");
    assert_eq!(items[0]["uid"], proj.as_str());
    assert_eq!(items[0]["full_name"], "alice/proj");
    assert_eq!(body["next_cursor"], Value::Null);

    for name in ["alice/unnamed", "bob/secret", "alice/missing"] {
        let page = env.get(&format!("/_api/v1/repos?full_name={name}"), &bearer).await;
        assert_eq!(page.status, StatusCode::OK, "{name}: {}", page.body);
        assert_eq!(json(&page)["items"], Value::Array(Vec::new()), "{name}");
    }
    let page = env.get("/_api/v1/repos?full_name=..", &bearer).await;
    assert_eq!(code(&page), "invalid_parameter");
}

#[tokio::test]
async fn can_lists_what_the_lower_of_owner_and_token_allows() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    account(&env.ctx, "bob", None).await;
    let proj = env.repo("alice/proj", Visibility::Private).await;
    let lib = env.repo("bob/lib", Visibility::Private).await;
    env.grant(&lib, "alice", Permission::Developer).await;

    let cases = [
        (
            ADMIN,
            Permission::Owner,
            &proj,
            serde_json::json!(["read", "write", "admin"]),
        ),
        (READ, Permission::Owner, &proj, serde_json::json!(["read"])),
        (ADMIN, Permission::Reporter, &proj, serde_json::json!(["read"])),
        (ADMIN, Permission::Owner, &lib, serde_json::json!(["read", "write"])),
    ];
    for (scopes, ceiling, repo, can) in cases {
        let bearer = env
            .token(&alice.uid, scopes, BTreeMap::from([(repo.clone(), ceiling)]))
            .await;
        let page = env.get(&repo_uri(repo), &bearer).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_eq!(json(&page)["can"], can, "{scopes:?} {ceiling:?} {repo}");
        let listed = json(&env.get("/_api/v1/repos", &bearer).await);
        assert_eq!(listed["items"][0]["can"], can, "the list says the same");

        let patch = env
            .call(
                Method::PATCH,
                &repo_uri(repo),
                &bearer,
                Some(r#"{"archived":false}"#),
                None,
            )
            .await;
        let admin = can.as_array().unwrap().contains(&Value::from("admin"));
        assert_eq!(
            patch.status == StatusCode::OK,
            admin,
            "`can` matches what PATCH allows: {}",
            patch.body
        );
    }
}

/// Editing a repo isn't giving it away: its namespace may be another account's by
/// now, and the edit somebody else's who was given the repo (#1418, CWE-708).
#[tokio::test]
async fn an_edit_leaves_the_owner_of_a_repo_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let uid = env.repo("root/proj", Visibility::Private).await;
    let bearer = env
        .token(&root.uid, ADMIN, BTreeMap::from([(uid.clone(), Permission::Owner)]))
        .await;
    let backend = env.ctx.backend();
    // The token's owner reaches the repo by a grant, whoever it is of.
    let (user, etag) = access::get_user(backend.as_ref(), &env.ctx.cipher, "root")
        .await
        .unwrap();
    let mut user = user.unwrap();
    user.repos.insert(uid.clone(), Permission::Owner);
    let _ = access::put_user(backend.as_ref(), &env.ctx.cipher, &user, etag.as_deref())
        .await
        .unwrap();
    let remote = env.ctx.remote_for_uid(&uid);

    for owner in [Some(OwnerRef::User(Uid::new())), None] {
        let (mut config, etag) = remote.get_repo_config().await.unwrap();
        config.owner.clone_from(&owner);
        let stored = settings::put_repo_config(
            backend.as_ref(),
            uid.as_str(),
            &config,
            etag.as_deref(),
            &env.ctx.cipher,
        );
        assert_eq!(stored.await.unwrap(), Cas::Ok);

        let edit = format!(r#"{{"description":"{}"}}"#, owner.is_some());
        let page = env
            .call(Method::PATCH, &repo_uri(&uid), &bearer, Some(&edit), None)
            .await;

        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let config = remote.get_repo_config().await.unwrap().0;
        assert_eq!(config.description, Some(owner.is_some().to_string()));
        assert_eq!(config.owner, owner);
    }
}

/// `settings:write` runs the repo, which puts `permission` at `owner`, and says
/// nothing of writing its code.
#[tokio::test]
async fn can_has_no_write_without_contents_write() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    let proj = env.repo("alice/proj", Visibility::Private).await;

    let cases = [
        (Level::Read, serde_json::json!(["read", "admin"])),
        (Level::Write, serde_json::json!(["read", "write", "admin"])),
    ];
    for (contents, can) in cases {
        let grant = ApiGrant {
            permissions: BTreeMap::from([(Subject::Contents, contents), (Subject::Settings, Level::Write)]),
            ..ApiGrant::default()
        };
        let repos = BTreeMap::from([(proj.clone(), Permission::Owner)]);
        let secret = domain::pat::create_api(&env.ctx, &alice.uid, "agent", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap()
            .1;
        let bearer = format!("Bearer {secret}");
        let page = env.get(&repo_uri(&proj), &bearer).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_eq!(json(&page)["permission"], "owner");
        assert_eq!(json(&page)["can"], can, "{contents:?}");
        let listed = json(&env.get("/_api/v1/repos", &bearer).await);
        assert_eq!(listed["items"][0]["can"], can, "the list says the same");
        let found = json(&env.get("/_api/v1/search?q=proj&type=repos", &bearer).await);
        assert_eq!(found["items"][0]["can"], can, "{found}");
    }
}

#[tokio::test]
async fn a_path_confined_token_still_sees_and_resolves_its_repo() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    let proj = env.repo("alice/proj", Visibility::Private).await;
    let other = env.repo("alice/other", Visibility::Private).await;
    let bearer = env
        .confined_token(
            &alice.uid,
            READ,
            BTreeMap::from([(proj.clone(), Permission::Owner)]),
            BTreeMap::from([(proj.clone(), BTreeSet::from(["docs".to_string()]))]),
        )
        .await;

    let page = env.get(&repo_uri(&proj), &bearer).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["can"], serde_json::json!(["read"]));
    let found = json(&env.get("/_api/v1/repos?full_name=alice/proj", &bearer).await);
    assert_eq!(found["items"][0]["uid"], proj.as_str());
    let page = env.get(&repo_uri(&other), &bearer).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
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
    assert_eq!(json(&dry)["url"], Value::Null);
    assert_eq!(json(&dry)["full_name"], "root/New-Tool");
    assert!(!env.exists("root/New-Tool").await, "a dry run creates nothing");

    let page = env
        .call(Method::POST, "/_api/v1/repos", &bearer, Some(body), None)
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let created = json(&page);
    let uid = env.uid("root/New-Tool").await;
    assert_eq!(page.headers[header::LOCATION], format!("/_api/v1/repos/{uid}"));
    assert_eq!(created["url"], format!("http://gq.example:8080/_api/v1/repos/{uid}"));
    assert_eq!(
        created["can"],
        Value::Array(Vec::new()),
        "the token doesn't name it yet"
    );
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
async fn creating_with_repo_admin_needs_an_admin_owner() {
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
        .call(
            Method::POST,
            &format!("{}?dry_run=true", fork_uri(&source)),
            &bearer,
            None,
            None,
        )
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    assert_eq!(json(&dry)["full_name"], "alice/lib");
    assert!(!env.exists("alice/lib").await, "a dry run forks nothing");

    let page = env.call(Method::POST, &fork_uri(&source), &bearer, None, None).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let body = json(&page);
    assert_eq!(body["full_name"], "alice/lib");
    assert_eq!(body["description"], "the description");
    assert_eq!(body["visibility"], "public");
    assert_eq!(
        page.headers[header::LOCATION],
        format!("/_api/v1/repos/{}", env.uid("alice/lib").await)
    );
    assert_eq!(env.stored("alice/lib").await.forked_from, Some(source.clone()));

    let named = env
        .call(
            Method::POST,
            &fork_uri(&source),
            &bearer,
            Some(r#"{"name":"lib two"}"#),
            None,
        )
        .await;
    assert_eq!(named.status, StatusCode::CREATED, "{}", named.body);
    assert_eq!(json(&named)["full_name"], "alice/lib-two");

    let again = env.call(Method::POST, &fork_uri(&source), &bearer, None, None).await;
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
    let scopes = BTreeMap::from([(source.clone(), Permission::Owner)]);

    let writer = env.token(&alice.uid, WRITE, scopes.clone()).await;
    let page = env
        .call(
            Method::POST,
            &fork_uri(&source),
            &writer,
            Some(r#"{"namespace":"bob"}"#),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);

    let reader = env.token(&alice.uid, READ, scopes).await;
    let page = env.call(Method::POST, &fork_uri(&source), &reader, None, None).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert!(!env.exists("alice/lib").await);
}

#[tokio::test]
async fn update_changes_only_the_given_settings() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    let proj = env.repo("alice/proj", Visibility::Unlisted).await;
    let bearer = env
        .token(&alice.uid, ADMIN, BTreeMap::from([(proj.clone(), Permission::Owner)]))
        .await;

    let dry = env
        .call(
            Method::PATCH,
            &format!("{}?dry_run=true", repo_uri(&proj)),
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
            &repo_uri(&proj),
            &bearer,
            Some(r#"{"visibility":"private","archived":true}"#),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["visibility"], "private");
    let config = env.stored("alice/proj").await;
    assert_eq!(config.visibility, Visibility::Private);
    assert!(config.archived);
    assert_eq!(config.description.as_deref(), Some("the description"));

    let cleared = env
        .call(
            Method::PATCH,
            &repo_uri(&proj),
            &bearer,
            Some(r#"{"description":""}"#),
            None,
        )
        .await;
    assert_eq!(json(&cleared)["description"], Value::Null);
    assert_eq!(env.stored("alice/proj").await.description, None);
}

#[tokio::test]
async fn a_token_closes_a_repo_and_never_opens_it() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let tiers = [
        Visibility::Public,
        Visibility::Limited,
        Visibility::Private,
        Visibility::Unlisted,
    ];
    let mut repos = Vec::new();
    for from in tiers {
        repos.push((from, env.repo(&format!("root/{from}"), from).await));
    }
    let named = repos.iter().map(|(_, uid)| (uid.clone(), Permission::Owner)).collect();
    let bearer = env.token(&root.uid, ADMIN, named).await;

    for (from, uid) in &repos {
        let name = format!("root/{from}");
        let private_last = tiers.iter().filter(|to| **to != Visibility::Private);
        for to in private_last.chain(&[Visibility::Private]) {
            let allowed = to == from || *to == Visibility::Private;
            let body = format!(r#"{{"visibility":"{to}","description":"{from} to {to}"}}"#);
            for uri in [format!("{}?dry_run=true", repo_uri(uid)), repo_uri(uid)] {
                let page = env.call(Method::PATCH, &uri, &bearer, Some(&body), None).await;
                if allowed {
                    assert_eq!(page.status, StatusCode::OK, "{from} to {to}: {}", page.body);
                    continue;
                }
                assert_eq!(page.status, StatusCode::FORBIDDEN, "{from} to {to}: {}", page.body);
                assert_eq!(code(&page), "forbidden");
                assert!(page.body.contains("on the web"), "{}", page.body);
            }
            let stored = env.stored(&name).await;
            assert_eq!(stored.visibility, if allowed { *to } else { *from }, "{from} to {to}");
            let edited = stored.description == Some(format!("{from} to {to}"));
            assert_eq!(edited, allowed, "a refused change writes no other field either");
        }
    }
}

#[tokio::test]
async fn a_token_archives_a_repo_and_never_unarchives_it() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let proj = env.repo("root/proj", Visibility::Private).await;
    let bearer = env
        .token(&root.uid, ADMIN, BTreeMap::from([(proj.clone(), Permission::Owner)]))
        .await;
    let send = |uri: String, body: &'static str| {
        let (env, bearer) = (&env, &bearer);
        async move { env.call(Method::PATCH, &uri, bearer, Some(body), None).await }
    };

    for body in [r#"{"archived":false}"#, r#"{"archived":true}"#, r#"{"archived":true}"#] {
        let page = send(repo_uri(&proj), body).await;
        assert_eq!(page.status, StatusCode::OK, "{body}: {}", page.body);
    }
    for uri in [format!("{}?dry_run=true", repo_uri(&proj)), repo_uri(&proj)] {
        let page = send(uri, r#"{"archived":false,"description":"back"}"#).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
        assert_eq!(code(&page), "forbidden");
        assert!(page.body.contains("on the web"), "{}", page.body);
    }
    let stored = env.stored("root/proj").await;
    assert!(stored.archived);
    assert_eq!(stored.description.as_deref(), Some("the description"));
}

#[tokio::test]
async fn update_needs_the_settings_tier_which_repo_write_does_not_reach() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    let proj = env.repo("alice/proj", Visibility::Private).await;
    let bearer = env
        .token(&alice.uid, WRITE, BTreeMap::from([(proj.clone(), Permission::Owner)]))
        .await;

    let page = env
        .call(
            Method::PATCH,
            &repo_uri(&proj),
            &bearer,
            Some(r#"{"archived":true}"#),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(code(&page), "forbidden");

    let page = env.call(Method::DELETE, &repo_uri(&proj), &bearer, None, None).await;
    assert_eq!(page.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(code(&page), "method_not_allowed");
}

#[tokio::test]
async fn an_etag_from_a_get_guards_a_patch_with_if_match() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    let proj = env.repo("alice/proj", Visibility::Private).await;
    let bearer = env
        .token(&alice.uid, ADMIN, BTreeMap::from([(proj.clone(), Permission::Owner)]))
        .await;
    let uri = repo_uri(&proj);

    let read = env.get(&uri, &bearer).await;
    let first = etag(&read);
    assert!(
        first.starts_with('"') && first.ends_with('"') && first.len() > 2,
        "{first}"
    );
    assert_eq!(
        etag(&env.get(&uri, &bearer).await),
        first,
        "an unchanged repo keeps its tag"
    );

    let patch = |body: &'static str, tag: Option<String>, key: Option<&'static str>| {
        let uri = uri.clone();
        let bearer = bearer.clone();
        let env = &env;
        async move {
            env.call_if(Method::PATCH, &uri, &bearer, Some(body), key, tag.as_deref())
                .await
        }
    };

    let applied = patch(r#"{"description":"first"}"#, Some(first.clone()), Some("k-1")).await;
    assert_eq!(applied.status, StatusCode::OK, "{}", applied.body);
    let second = etag(&applied);
    assert_ne!(second, first);
    assert_eq!(
        etag(&env.get(&uri, &bearer).await),
        second,
        "the PATCH answers the GET's tag"
    );

    let replayed = patch(r#"{"description":"first"}"#, Some(first.clone()), Some("k-1")).await;
    assert_eq!(
        replayed.status,
        StatusCode::OK,
        "a retry replays, not 412: {}",
        replayed.body
    );
    assert_eq!(replayed.headers[idempotency::REPLAYED_HEADER], "true");

    for stale in [first.clone(), format!("W/{second}"), "\"nope\"".to_string()] {
        let refused = patch(r#"{"description":"stale"}"#, Some(stale.clone()), None).await;
        assert_eq!(
            refused.status,
            StatusCode::PRECONDITION_FAILED,
            "{stale}: {}",
            refused.body
        );
        assert_eq!(code(&refused), "precondition_failed");
    }
    assert_eq!(env.stored("alice/proj").await.description.as_deref(), Some("first"));

    let dry = env
        .call_if(
            Method::PATCH,
            &format!("{uri}?dry_run=true"),
            &bearer,
            Some(r#"{"description":"x"}"#),
            None,
            Some(&first),
        )
        .await;
    assert_eq!(dry.status, StatusCode::PRECONDITION_FAILED, "a dry run checks it too");

    let listed = patch(r#"{"description":"second"}"#, Some(format!("\"old\", {second}")), None).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    let any = patch(r#"{"description":"third"}"#, Some("*".to_string()), None).await;
    assert_eq!(any.status, StatusCode::OK, "{}", any.body);
    let blind = patch(r#"{"description":"fourth"}"#, None, None).await;
    assert_eq!(blind.status, StatusCode::OK, "If-Match stays optional: {}", blind.body);
    assert_eq!(env.stored("alice/proj").await.description.as_deref(), Some("fourth"));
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
    let _ = s3db::payload::put_json(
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
    let seed = repo_uri(&env.uid("root/seed").await);
    let old = env.get(&seed, &bearer).await;
    assert_eq!(old.status, StatusCode::OK, "{}", old.body);
    assert_eq!(json(&old)["created_at"], Value::Null);
    assert_eq!(json(&old)["updated_at"], Value::Null);

    set_stamps(&env, "root/seed", Some(1_000_000_000), Some(1_000_000_000)).await;
    let patched = env
        .call(
            Method::PATCH,
            &seed,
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

#[tokio::test]
async fn whoami_says_nothing_of_a_deleted_repo_until_it_is_restored() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    let gone = env.repo("alice/gone", Visibility::Private).await;
    let bearer = env
        .token(
            &alice.uid,
            &[ApiScope::RepoRead, ApiScope::TrackerRead],
            BTreeMap::from([(gone.clone(), Permission::Owner)]),
        )
        .await;
    let resolved = env.ctx.resolve_repo("alice/gone").await.unwrap().unwrap();
    let scope = async || {
        let page = env.get("/_api/v1/whoami", &bearer).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        json(&page)["repos"]["items"][0].take()
    };

    gitquarry_core::domain::repo::delete(&env.ctx, &resolved, "alice/gone")
        .await
        .unwrap();
    let deleted = scope().await;
    assert_eq!(deleted["repo_uid"], gone.as_str());
    for key in ["repo", "permission", "tracker_permission"] {
        assert_eq!(deleted[key], Value::Null, "{key}: {deleted}");
    }

    gitquarry_core::domain::repo::restore(&env.ctx, &resolved)
        .await
        .unwrap();
    let restored = scope().await;
    assert_eq!(restored["repo"], "alice/gone");
    assert_eq!(restored["permission"], "reporter");
    assert_eq!(restored["tracker_permission"], "reporter");
}

#[tokio::test]
async fn a_fork_over_the_copy_limit_is_rate_limited_and_can_be_retried() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    let proj = env.repo("alice/proj", Visibility::Private).await;
    let bearer = env
        .token(&alice.uid, WRITE, BTreeMap::from([(proj.clone(), Permission::Owner)]))
        .await;
    let body = Some(r#"{"name":"copy"}"#);
    let slots = (
        env.ctx.copy_slots.take("alice").await.unwrap(),
        env.ctx.copy_slots.take("alice").await.unwrap(),
    );

    tokio::time::pause();
    let refused = env.call(Method::POST, &fork_uri(&proj), &bearer, body, Some("k")).await;
    tokio::time::resume();
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS, "{}", refused.body);
    assert_eq!(code(&refused), "rate_limited");
    assert_eq!(refused.headers[header::RETRY_AFTER], "30");
    assert!(!env.exists("alice/copy").await);

    drop(slots);
    let made = env.call(Method::POST, &fork_uri(&proj), &bearer, body, Some("k")).await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
}

#[tokio::test]
async fn a_fork_over_the_owners_quota_is_forbidden_in_a_dry_run_too() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    let proj = env.repo("alice/proj", Visibility::Private).await;
    let resolved = env.ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    let (config, etag) = resolved.remote.get_repo_config().await.unwrap();
    let _ = gitquarry_core::storage::settings::put_repo_config(
        env.ctx.backend().as_ref(),
        proj.as_str(),
        &RepoConfig {
            pack_bytes: 500,
            ..config
        },
        etag.as_deref(),
        &env.ctx.cipher,
    )
    .await
    .unwrap();
    let _ = domain::user::set_storage_quota(&env.ctx, "alice", Some(499), Locale::En)
        .await
        .unwrap();
    let bearer = env
        .token(&alice.uid, WRITE, BTreeMap::from([(proj.clone(), Permission::Owner)]))
        .await;
    let body = Some(r#"{"name":"copy"}"#);

    for uri in [format!("{}?dry_run=true", fork_uri(&proj)), fork_uri(&proj)] {
        let refused = env.call(Method::POST, &uri, &bearer, body, None).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{uri}: {}", refused.body);
        assert_eq!(code(&refused), "forbidden", "{uri}");
        assert!(refused.body.contains("quota"), "{uri}: {}", refused.body);
    }
    assert!(!env.exists("alice/copy").await);
}

#[tokio::test]
async fn a_create_or_fork_past_the_repo_limit_is_forbidden_in_a_dry_run_too_but_for_an_admin() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env {
        ctx: Arc::new(AppContext {
            max_repos_per_account: std::num::NonZeroU32::new(1),
            ..gitquarry_test_support::ctx(dir.path())
        }),
    };
    let root = env.admin("root").await;
    let alice = account(&env.ctx, "alice", None).await;
    let seed = env.repo("alice/seed", Visibility::Private).await;
    let held = BTreeMap::from([(seed.clone(), Permission::Owner)]);
    let grant = ApiGrant {
        scopes: BTreeSet::from([ApiScope::RepoCreate]),
        create_in: Some(CreateIn::Own),
        ..ApiGrant::default()
    };
    let secret = domain::pat::create_api(&env.ctx, &alice.uid, "maker", BTreeMap::new(), grant, Lifetime::Default);
    let creates = format!("Bearer {}", secret.await.unwrap().unwrap().1);
    let forks = env.token(&alice.uid, WRITE, held).await;
    let body = Some(r#"{"name":"more"}"#);

    for (uri, bearer) in [("/_api/v1/repos".to_string(), &creates), (fork_uri(&seed), &forks)] {
        for uri in [format!("{uri}?dry_run=true"), uri] {
            let refused = env.call(Method::POST, &uri, bearer, body, None).await;
            assert_eq!(refused.status, StatusCode::FORBIDDEN, "{uri}: {}", refused.body);
            assert_eq!(code(&refused), "forbidden", "{uri}");
            assert!(refused.body.contains("limit of 1 repos"), "{uri}: {}", refused.body);
        }
    }
    assert!(!env.exists("alice/more").await);

    let bearer = env.token(&root.uid, ADMIN, env.seed("root").await).await;
    for uri in ["/_api/v1/repos?dry_run=true", "/_api/v1/repos"] {
        let page = env.call(Method::POST, uri, &bearer, body, None).await;
        assert!(page.status.is_success(), "{uri}: {}", page.body);
    }
    assert!(env.exists("root/more").await);
}

#[tokio::test]
async fn whoami_names_only_the_repos_the_owner_can_read() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    account(&env.ctx, "bob", None).await;
    let secret = env.repo("bob/secret", Visibility::Private).await;
    let by_link = env.repo("bob/by-link", Visibility::Unlisted).await;
    let open = env.repo("bob/open", Visibility::Public).await;
    let bearer = env
        .token(
            &alice.uid,
            &[ApiScope::RepoRead],
            [&secret, &by_link, &open]
                .into_iter()
                .map(|uid| (uid.clone(), Permission::Owner))
                .collect(),
        )
        .await;
    let name = async |uid: &Uid| {
        let page = env.get("/_api/v1/whoami", &bearer).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let body = json(&page);
        let items = body["repos"]["items"].as_array().unwrap();
        items.iter().find(|item| item["repo_uid"] == uid.as_str()).unwrap()["repo"].clone()
    };
    let grant = async |perm| {
        let _ = gitquarry_core::domain::repo::set_permission(&env.ctx, &secret, "alice", perm, Locale::En)
            .await
            .unwrap();
    };

    assert_eq!(name(&open).await, "bob/open");
    assert_eq!(name(&by_link).await, Value::Null);
    assert_eq!(name(&secret).await, Value::Null);

    grant(Some(Permission::Reporter)).await;
    assert_eq!(name(&secret).await, "bob/secret");
    grant(None).await;
    assert_eq!(name(&secret).await, Value::Null);
}

/// Whatever the request has read of the token and of the account by the time its
/// owner is made an instance admin, it is one or the other: never the token as it
/// was with the account as it is.
#[tokio::test]
async fn an_older_repo_admin_token_creates_nowhere_new_while_its_owner_is_made_an_admin() {
    for of_account in [true, false] {
        let mut moments = 0;
        while promoted_before(of_account, moments).await {
            moments += 1;
        }
        assert!(moments > 0, "never read, of the account: {of_account}");
    }
}

/// Has alice's older token ask for a repo of bob's, and makes her an admin right
/// before the read `skips` lets come to. Whether there was such a read.
async fn promoted_before(of_account: bool, skips: usize) -> bool {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = Env::new(&dir.path().join("elsewhere"));
    let alice = account(&elsewhere.ctx, "alice", None).await;
    account(&elsewhere.ctx, "bob", None).await;
    let bearer = elsewhere.token(&alice.uid, ADMIN, elsewhere.seed("alice").await).await;
    let backend = elsewhere.ctx.backend();
    let tokens = access::list_tokens_for_owner(backend.as_ref(), &elsewhere.ctx.cipher, &alice.uid).await;
    let token = tokens.unwrap().remove(0).uid;
    stored_by_names(backend.as_ref(), &elsewhere.ctx.cipher, &token, ADMIN).await;

    let ctx = Arc::clone(&elsewhere.ctx);
    let promoting = async move {
        let set = domain::user::set_admin(&ctx, "alice", true, &mut RoleTokens::default(), Locale::En).await;
        set.unwrap();
    };
    let key = if of_account {
        ".conf/users/alice.json".to_string()
    } else {
        format!(".conf/pat/{token}.json")
    };
    let racing = Arc::new(Interrupted::new(backend, Before::Get, key, promoting).skipping(skips));
    let server = Env {
        ctx: Arc::new(AppContext {
            backend: Arc::clone(&racing) as Arc<dyn Backend>,
            cipher: Arc::clone(&elsewhere.ctx.cipher),
            ..gitquarry_test_support::ctx(&dir.path().join("server"))
        }),
    };
    let body = r#"{"namespace":"bob","name":"planted"}"#;
    let page = server
        .call(Method::POST, "/_api/v1/repos", &bearer, Some(body), None)
        .await;

    assert_eq!(
        page.status,
        StatusCode::FORBIDDEN,
        "read {skips}, of the account: {of_account}: {}",
        page.body
    );
    assert!(!elsewhere.exists("bob/planted").await);
    racing.happened().await
}
