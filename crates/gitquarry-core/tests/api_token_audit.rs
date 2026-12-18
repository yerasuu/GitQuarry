//! `GET /_api/v1/tokens/self/audit` as a client sees it, through
//! `api::router`: a token reads the events its own writes caused, and
//! nothing about other tokens or repos it can't read.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::idempotency;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken, User};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::token_audit;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, account, send};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const AUDIT: &str = "/_api/v1/tokens/self/audit";
const ADMIN: &[ApiScope] = &[ApiScope::RepoAdmin];

struct Token {
    uid: Uid,
    bearer: String,
}

struct Env {
    ctx: Arc<AppContext>,
}

impl Env {
    fn new(dir: &std::path::Path) -> Env {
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

    async fn repo(&self, full_name: &str) -> Uid {
        gitquarry_core::domain::repo::create(&self.ctx, full_name, None, None, None, Visibility::Private)
            .await
            .unwrap()
            .unwrap()
            .uid
    }

    async fn token(
        &self,
        owner: &Uid,
        repos: BTreeMap<Uid, Permission>,
        paths: BTreeMap<Uid, BTreeSet<String>>,
    ) -> Token {
        let grant = ApiGrant {
            scopes: ADMIN.iter().copied().collect(),
            paths,
        };
        let (token, secret) = domain::pat::create_api(&self.ctx, owner, "agent", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap();
        Token {
            uid: token.uid,
            bearer: format!("Bearer {secret}"),
        }
    }

    /// A `repo:admin` token of `owner`'s over one seed repo it did not make.
    async fn seeded(&self, owner: &Uid, namespace: &str) -> Token {
        let seed = self.repo(&format!("{namespace}/seed")).await;
        self.token(owner, BTreeMap::from([(seed, Permission::Owner)]), BTreeMap::new())
            .await
    }

    async fn call(&self, method: Method, uri: &str, token: &Token, body: Option<&str>, key: Option<&str>) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "gq.example:8080")
            .header(header::AUTHORIZATION, &token.bearer);
        if let Some(key) = key {
            request = request.header(idempotency::HEADER, key);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        send(&app, request.body(body).unwrap()).await
    }

    async fn create(&self, token: &Token, name: &str, key: Option<&str>) {
        let body = format!(r#"{{"name":"{name}"}}"#);
        let page = self.call(Method::POST, "/_api/v1/repos", token, Some(&body), key).await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    }

    /// Adds the repo named `full_name` by its uid, as a client would after
    /// the create or fork that answered it.
    async fn add(&self, token: &Token, full_name: &str) {
        let uid = self.ctx.resolve_repo(full_name).await.unwrap().unwrap().uid;
        let body = format!(r#"{{"repos":["{uid}"]}}"#);
        let page = self
            .call(Method::POST, "/_api/v1/tokens/self/repos", token, Some(&body), None)
            .await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    }

    async fn audit(&self, token: &Token, query: &str) -> Value {
        let page = self
            .call(Method::GET, &format!("{AUDIT}{query}"), token, None, None)
            .await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        json(&page)
    }
}

fn json(page: &Page) -> Value {
    assert_eq!(page.headers[header::CONTENT_TYPE], "application/json", "{}", page.body);
    serde_json::from_str(&page.body).unwrap()
}

/// `(action, repo)` of each item, in the order given.
fn events(body: &Value) -> Vec<(String, Value)> {
    body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| (item["action"].as_str().unwrap().to_string(), item["repo"].clone()))
        .collect()
}

fn event(action: &str, repo: &str) -> (String, Value) {
    (action.to_string(), Value::from(repo))
}

#[tokio::test]
async fn a_tokens_writes_show_in_its_own_trail_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.admin("alice").await;
    let token = env.seeded(&alice.uid, "alice").await;
    assert_eq!(env.audit(&token, "").await["items"], serde_json::json!([]));

    env.create(&token, "made", Some("create-made-1")).await;
    // Made but not added yet: the token sees it as its owner can.
    let body = env.audit(&token, "").await;
    assert_eq!(events(&body), [event("repo.create", "alice/made")]);
    let item = &body["items"][0];
    assert_eq!(item["request_id"], "create-made-1");
    assert_eq!(item["outcome"], "ok");
    assert!(item["at"].as_str().unwrap().ends_with('Z'), "{item}");
    let mut keys: Vec<_> = item.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["action", "at", "outcome", "repo", "request_id"],
        "nothing else leaks"
    );

    env.add(&token, "alice/made").await;
    let body = env.audit(&token, "").await;
    assert_eq!(
        events(&body),
        [event("pat.add_repo", "alice/made"), event("repo.create", "alice/made")]
    );
    assert_eq!(body["items"][0]["request_id"], Value::Null);
    assert_eq!(body["next_cursor"], Value::Null);
}

#[tokio::test]
async fn another_token_never_sees_them() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.admin("alice").await;
    let bob = account(&env.ctx, "bob", None).await;
    let token = env.seeded(&alice.uid, "alice").await;
    env.create(&token, "made", None).await;
    env.add(&token, "alice/made").await;

    // Same owner, and naming the very repo the events are about.
    let made = env.ctx.resolve_repo("alice/made").await.unwrap().unwrap().uid;
    let sibling = env
        .token(&alice.uid, BTreeMap::from([(made, Permission::Owner)]), BTreeMap::new())
        .await;
    assert_eq!(env.audit(&sibling, "").await["items"], serde_json::json!([]));
    let stranger = env.seeded(&bob.uid, "bob").await;
    assert_eq!(env.audit(&stranger, "").await["items"], serde_json::json!([]));
}

#[tokio::test]
async fn a_deleted_repo_drops_out_of_the_trail() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.admin("alice").await;
    account(&env.ctx, "bob", None).await;
    let source = env.repo("bob/lib").await;
    let fork_uri = format!("/_api/v1/repos/{source}/forks");
    gitquarry_core::domain::repo::set_permission(&env.ctx, &source, "alice", Some(Permission::Reporter), Locale::En)
        .await
        .unwrap();
    let token = env
        .token(
            &alice.uid,
            BTreeMap::from([(source.clone(), Permission::Owner)]),
            BTreeMap::new(),
        )
        .await;
    env.create(&token, "made", None).await;
    let fork = env
        .call(Method::POST, &fork_uri, &token, Some(r#"{"name":"fork"}"#), None)
        .await;
    assert_eq!(fork.status, StatusCode::CREATED, "{}", fork.body);
    let body = env.audit(&token, "").await;
    assert_eq!(
        events(&body),
        [event("repo.fork", "alice/fork"), event("repo.create", "alice/made")]
    );

    let made = env.ctx.resolve_repo("alice/made").await.unwrap().unwrap();
    gitquarry_core::domain::repo::delete(&env.ctx, &made, "alice/made")
        .await
        .unwrap();
    assert_eq!(events(&env.audit(&token, "").await), [event("repo.fork", "alice/fork")]);
}

#[tokio::test]
async fn a_path_confined_token_sees_only_the_repos_it_names() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.admin("alice").await;
    account(&env.ctx, "bob", None).await;
    let source = env.repo("bob/lib").await;
    let fork_uri = format!("/_api/v1/repos/{source}/forks");
    gitquarry_core::domain::repo::set_permission(&env.ctx, &source, "alice", Some(Permission::Reporter), Locale::En)
        .await
        .unwrap();
    let docs = BTreeSet::from(["docs".to_string()]);
    let token = env
        .token(
            &alice.uid,
            BTreeMap::from([(source.clone(), Permission::Reporter)]),
            BTreeMap::from([(source, docs)]),
        )
        .await;
    let fork = env.call(Method::POST, &fork_uri, &token, None, None).await;
    assert_eq!(fork.status, StatusCode::CREATED, "{}", fork.body);
    let fork_uid = Uid::from(json(&fork)["uid"].as_str().unwrap().to_string());
    assert_eq!(
        env.audit(&token, "").await["items"],
        serde_json::json!([]),
        "not named yet"
    );

    env.add(&token, "alice/lib").await;
    assert_eq!(
        events(&env.audit(&token, "").await),
        [event("pat.add_repo", "alice/lib"), event("repo.fork", "alice/lib")]
    );

    // Out of its scope again: out of its trail too.
    let backend = env.ctx.backend();
    let (stored, etag) = PersonalAccessToken::get(backend.as_ref(), &env.ctx.cipher, token.uid.as_str())
        .await
        .unwrap();
    let mut stored = stored.unwrap();
    stored.scopes.remove(&fork_uid);
    stored.api.as_mut().unwrap().paths.remove(&fork_uid);
    stored
        .put(backend.as_ref(), &env.ctx.cipher, etag.as_deref())
        .await
        .unwrap();
    assert_eq!(env.audit(&token, "").await["items"], serde_json::json!([]));
}

#[tokio::test]
async fn the_trail_pages_with_a_cursor_bound_to_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.admin("alice").await;
    let token = env.seeded(&alice.uid, "alice").await;
    for name in ["one", "two", "three"] {
        env.create(&token, name, None).await;
    }

    let first = env.audit(&token, "?limit=2").await;
    assert_eq!(first["items"].as_array().unwrap().len(), 2);
    let cursor = first["next_cursor"].as_str().unwrap().to_string();
    let second = env.audit(&token, &format!("?limit=2&cursor={cursor}")).await;
    assert_eq!(second["next_cursor"], Value::Null);
    let mut repos: Vec<_> = events(&first)
        .into_iter()
        .chain(events(&second))
        .map(|(action, repo)| {
            assert_eq!(action, "repo.create");
            repo.as_str().unwrap().to_string()
        })
        .collect();
    repos.sort_unstable();
    assert_eq!(repos, ["alice/one", "alice/three", "alice/two"]);

    let other = env.seeded(&alice.uid, "other").await;
    let stolen = env
        .call(
            Method::GET,
            &format!("{AUDIT}?limit=2&cursor={cursor}"),
            &other,
            None,
            None,
        )
        .await;
    assert_eq!(stolen.status, StatusCode::BAD_REQUEST, "{}", stolen.body);
    assert_eq!(json(&stolen)["code"], "invalid_cursor");
    let refiltered = env
        .call(
            Method::GET,
            &format!("{AUDIT}?limit=2&action=repo.create&cursor={cursor}"),
            &token,
            None,
            None,
        )
        .await;
    assert_eq!(json(&refiltered)["code"], "invalid_cursor", "bound to the filters too");
}

#[tokio::test]
async fn since_and_action_filter_the_trail() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.admin("alice").await;
    let token = env.seeded(&alice.uid, "alice").await;
    env.create(&token, "made", None).await;
    env.add(&token, "alice/made").await;

    assert_eq!(
        events(&env.audit(&token, "?action=repo.create").await),
        [event("repo.create", "alice/made")]
    );
    assert_eq!(
        env.audit(&token, "?action=release.create").await["items"],
        serde_json::json!([])
    );
    let all = env.audit(&token, "?since=2000-01-01T00:00:00Z").await;
    assert_eq!(all["items"].as_array().unwrap().len(), 2);
    let none = env.audit(&token, "?since=2999-01-01T00:00:00%2B02:00").await;
    assert_eq!(none["items"], serde_json::json!([]));
    assert_eq!(none["next_cursor"], Value::Null);

    for query in ["?since=yesterday", "?action=Repo.Create", "?limit=0"] {
        let page = env
            .call(Method::GET, &format!("{AUDIT}{query}"), &token, None, None)
            .await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{query}: {}", page.body);
        assert_eq!(json(&page)["code"], "invalid_parameter", "{query}");
    }
}

#[tokio::test]
async fn revoking_the_token_clears_its_trail_and_only_get_is_taken() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = env.admin("alice").await;
    let token = env.seeded(&alice.uid, "alice").await;
    env.create(&token, "made", None).await;

    let post = env.call(Method::POST, AUDIT, &token, Some("{}"), None).await;
    assert_eq!(post.status, StatusCode::METHOD_NOT_ALLOWED, "{}", post.body);

    let backend = env.ctx.backend();
    let (names, _) = token_audit::page_names(backend.as_ref(), &token.uid, None, 10)
        .await
        .unwrap();
    assert_eq!(names.len(), 1);
    domain::pat::revoke(&env.ctx, &alice.uid, token.uid.as_str(), false)
        .await
        .unwrap();
    let (names, _) = token_audit::page_names(backend.as_ref(), &token.uid, None, 10)
        .await
        .unwrap();
    assert!(names.is_empty(), "{names:?}");
    let gone = env.call(Method::GET, AUDIT, &token, None, None).await;
    assert_eq!(gone.status, StatusCode::UNAUTHORIZED, "{}", gone.body);
}
