//! `POST /_api/v1/tokens/self/repos` as a client sees it, through
//! `api::router`: a token adds to its own scope the repos it created or
//! forked, and nothing else.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::idempotency;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::domain::pat::MAX_REPOS_PER_TOKEN;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, PersonalAccessToken, User};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, account, send};
use s3db::Entity;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

const ADD: &str = "/_api/v1/tokens/self/repos";
const READ: &[ApiScope] = &[ApiScope::RepoRead];
const WRITE: &[ApiScope] = &[ApiScope::RepoWrite];
const ADMIN: &[ApiScope] = &[ApiScope::RepoAdmin];

struct Env {
    ctx: Arc<AppContext>,
}

/// A token as a test holds it: its uid, to read the stored record back, and
/// its bearer header value.
struct Token {
    uid: Uid,
    bearer: String,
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
        scopes: &[ApiScope],
        repos: BTreeMap<Uid, Permission>,
        paths: BTreeMap<Uid, BTreeSet<String>>,
        lifetime: Lifetime,
    ) -> Token {
        let grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            paths,
            ..ApiGrant::default()
        };
        let (token, secret) = domain::pat::create_api(&self.ctx, owner, "agent", repos, grant, lifetime)
            .await
            .unwrap()
            .unwrap();
        Token {
            uid: token.uid,
            bearer: format!("Bearer {secret}"),
        }
    }

    /// A token of `owner`'s over one seed repo in `namespace`: a token with
    /// repo scopes names at least one.
    async fn seeded(&self, owner: &Uid, namespace: &str, scopes: &[ApiScope]) -> Token {
        let seed = self.repo(&format!("{namespace}/seed")).await;
        self.token(
            owner,
            scopes,
            BTreeMap::from([(seed, Permission::Owner)]),
            BTreeMap::new(),
            Lifetime::Default,
        )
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

    async fn add(&self, token: &Token, body: &str) -> Page {
        self.call(Method::POST, ADD, token, Some(body), None).await
    }

    async fn create(&self, token: &Token, name: &str) -> Uid {
        let body = format!(r#"{{"name":"{name}"}}"#);
        let page = self
            .call(Method::POST, "/_api/v1/repos", token, Some(&body), None)
            .await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        Uid::from(json(&page)["uid"].as_str().unwrap().to_string())
    }

    async fn stored(&self, token: &Token) -> PersonalAccessToken {
        access::get_pat(self.ctx.backend().as_ref(), &self.ctx.cipher, token.uid.as_str())
            .await
            .unwrap()
            .unwrap()
    }
}

fn json(page: &Page) -> Value {
    assert_eq!(page.headers[header::CONTENT_TYPE], "application/json", "{}", page.body);
    serde_json::from_str(&page.body).unwrap()
}

/// An add request's body naming `uids`.
fn add_body(uids: &[&str]) -> String {
    json!({ "repos": uids }).to_string()
}

fn code(page: &Page) -> String {
    json(page)["code"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_token_adds_a_repo_it_created_and_then_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let token = env.seeded(&root.uid, "root", ADMIN).await;
    let made = env.create(&token, "made").await;

    let before = env
        .call(Method::GET, &format!("/_api/v1/repos/{made}"), &token, None, None)
        .await;
    assert_eq!(before.status, StatusCode::NOT_FOUND, "a create does not add the repo");

    let page = env.add(&token, &add_body(&[made.as_str()])).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = json(&page);
    assert_eq!(body["token_uid"], token.uid.as_str());
    assert_eq!(body["named"], 2);
    assert_eq!(body["max_named"], MAX_REPOS_PER_TOKEN);
    assert_eq!(body["repos"][0]["repo_uid"], made.as_str());
    assert_eq!(body["repos"][0]["repo"], "root/made");
    assert_eq!(body["repos"][0]["ceiling"], "owner");
    assert_eq!(body["repos"][0]["added"], true);
    assert_eq!(body["repos"][0]["paths"], Value::Null);
    assert_eq!(env.stored(&token).await.scopes.get(&made), Some(&Permission::Owner));

    let view = env
        .call(Method::GET, &format!("/_api/v1/repos/{made}"), &token, None, None)
        .await;
    assert_eq!(view.status, StatusCode::OK, "{}", view.body);
    assert_eq!(json(&view)["permission"], "owner");
}

#[tokio::test]
async fn a_requested_ceiling_is_kept_and_guest_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let token = env.seeded(&root.uid, "root", ADMIN).await;
    let made = env.create(&token, "made").await;

    let guest = env
        .add(&token, &json!({"repos": [made], "ceiling": "guest"}).to_string())
        .await;
    assert_eq!(guest.status, StatusCode::BAD_REQUEST, "{}", guest.body);
    assert_eq!(code(&guest), "invalid_parameter");

    let page = env
        .add(&token, &json!({"repos": [made], "ceiling": "developer"}).to_string())
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["repos"][0]["ceiling"], "developer");
    assert_eq!(env.stored(&token).await.scopes.get(&made), Some(&Permission::Developer));
}

#[tokio::test]
async fn the_ceiling_is_capped_at_the_owners_permission_when_added() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    account(&env.ctx, "bob", None).await;
    let _ = domain::group::create(&env.ctx, "team", None, alice.uid.clone(), None, Locale::En)
        .await
        .unwrap()
        .unwrap();
    let source = env.repo("bob/lib").await;
    let fork_uri = format!("/_api/v1/repos/{source}/forks");
    let _ = gitquarry_core::domain::repo::set_permission(
        &env.ctx,
        &source,
        "alice",
        Some(Permission::Reporter),
        Locale::En,
    )
    .await
    .unwrap();
    let token = env
        .token(
            &alice.uid,
            ADMIN,
            BTreeMap::from([(source, Permission::Reporter)]),
            BTreeMap::new(),
            Lifetime::Default,
        )
        .await;
    let fork = env
        .call(Method::POST, &fork_uri, &token, Some(r#"{"namespace":"team"}"#), None)
        .await;
    assert_eq!(fork.status, StatusCode::CREATED, "{}", fork.body);
    let fork_uid = json(&fork)["uid"].as_str().unwrap().to_string();

    let backend = env.ctx.backend();
    let (group, etag) = access::get_group(backend.as_ref(), &env.ctx.cipher, "team")
        .await
        .unwrap();
    let mut group = group.unwrap();
    domain::group::set_member(&env.ctx, &mut group, "alice", "maintainer", Locale::En)
        .await
        .unwrap();
    let _ = group
        .put(backend.as_ref(), &env.ctx.cipher, etag.as_deref())
        .await
        .unwrap();

    let page = env.add(&token, &add_body(&[&fork_uid])).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["repos"][0]["ceiling"], "maintainer");
}

#[tokio::test]
async fn a_repo_the_token_did_not_create_is_refused_and_the_scope_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let token = env.seeded(&root.uid, "root", ADMIN).await;
    // root owns it and could grant it, but the token didn't make it.
    let existing = env.repo("root/existing").await;
    // Made by another token of the same owner.
    let other = env.seeded(&root.uid, "root2", ADMIN).await;
    let theirs = env.create(&other, "theirs").await;
    let mine = env.create(&token, "mine").await;
    let missing = Uid::new();
    let before = env.stored(&token).await.scopes;

    for body in [
        add_body(&[existing.as_str()]),
        add_body(&[theirs.as_str()]),
        add_body(&[missing.as_str()]),
        add_body(&[mine.as_str(), existing.as_str()]),
        add_body(&[mine.as_str(), "not-a-uid"]),
        add_body(&["root/mine"]),
        add_body(&[&mine.as_str().to_uppercase()]),
        add_body(&["../x"]),
    ] {
        let page = env.add(&token, &body).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{body}: {}", page.body);
        assert_eq!(code(&page), "not_found", "{body}");
        assert_eq!(
            json(&page)["message"],
            "no such repo for this token",
            "{body}: the same answer as a missing repo"
        );
    }
    assert_eq!(env.stored(&token).await.scopes, before);
}

#[tokio::test]
async fn adding_needs_the_repo_admin_scope() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let alice = account(&env.ctx, "alice", None).await;
    account(&env.ctx, "bob", None).await;
    let source = env.repo("bob/lib").await;
    let fork_uri = format!("/_api/v1/repos/{source}/forks");
    let _ = gitquarry_core::domain::repo::set_permission(
        &env.ctx,
        &source,
        "alice",
        Some(Permission::Reporter),
        Locale::En,
    )
    .await
    .unwrap();
    let writer = env
        .token(
            &alice.uid,
            WRITE,
            BTreeMap::from([(source.clone(), Permission::Reporter)]),
            BTreeMap::new(),
            Lifetime::Default,
        )
        .await;
    // `repo:write` can fork, but not add the fork.
    let fork = env.call(Method::POST, &fork_uri, &writer, None, None).await;
    assert_eq!(fork.status, StatusCode::CREATED, "{}", fork.body);
    let fork_uid = json(&fork)["uid"].as_str().unwrap().to_string();
    let reader = env
        .token(
            &alice.uid,
            READ,
            BTreeMap::from([(source, Permission::Reporter)]),
            BTreeMap::new(),
            Lifetime::Default,
        )
        .await;

    for token in [&reader, &writer] {
        let before = env.stored(token).await.scopes;
        let page = env.add(token, &add_body(&[&fork_uid])).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
        assert_eq!(code(&page), "forbidden");
        assert_eq!(env.stored(token).await.scopes, before);
    }
}

/// `bob/lib`, private, on which `alice` is a maintainer, and an
/// `repo:admin` token of hers over it, confined to `paths` there if any.
async fn maintained(env: &Env, paths: &[&str]) -> (Uid, Token) {
    let alice = account(&env.ctx, "alice", None).await;
    account(&env.ctx, "bob", None).await;
    let source = env.repo("bob/lib").await;
    let _ = gitquarry_core::domain::repo::set_permission(
        &env.ctx,
        &source,
        "alice",
        Some(Permission::Maintainer),
        Locale::En,
    )
    .await
    .unwrap();
    let paths = if paths.is_empty() {
        BTreeMap::new()
    } else {
        BTreeMap::from([(source.clone(), paths.iter().map(|p| p.to_string()).collect())])
    };
    let token = env
        .token(
            &alice.uid,
            ADMIN,
            BTreeMap::from([(source.clone(), Permission::Maintainer)]),
            paths,
            Lifetime::Default,
        )
        .await;
    (source, token)
}

async fn visibility(env: &Env, full_name: &str) -> Visibility {
    let resolved = env.ctx.resolve_repo(full_name).await.unwrap().unwrap();
    resolved.remote.get_repo_config().await.unwrap().0.visibility
}

#[tokio::test]
async fn a_path_confined_token_can_neither_fork_nor_reconfigure_its_repo() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let (source, token) = maintained(&env, &["src"]).await;

    let fork = env
        .call(
            Method::POST,
            &format!("/_api/v1/repos/{source}/forks"),
            &token,
            None,
            None,
        )
        .await;
    let publish = env
        .call(
            Method::PATCH,
            &format!("/_api/v1/repos/{source}"),
            &token,
            Some(r#"{"visibility":"public"}"#),
            None,
        )
        .await;
    for page in [&fork, &publish] {
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
        assert_eq!(code(page), "forbidden");
        assert!(page.body.contains("spans all of it"), "{}", page.body);
    }
    assert!(env.ctx.resolve_repo("alice/lib").await.unwrap().is_none());
    assert_eq!(visibility(&env, "bob/lib").await, Visibility::Private);
}

#[tokio::test]
async fn an_unconfined_token_forks_adds_and_publishes_with_the_flip_audited() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let (source, token) = maintained(&env, &[]).await;

    let fork = env
        .call(
            Method::POST,
            &format!("/_api/v1/repos/{source}/forks"),
            &token,
            None,
            None,
        )
        .await;
    assert_eq!(fork.status, StatusCode::CREATED, "{}", fork.body);
    let fork_uid = json(&fork)["uid"].as_str().unwrap().to_string();
    let page = env.add(&token, &add_body(&[&fork_uid])).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["repos"][0]["paths"], Value::Null);
    let page = env
        .call(
            Method::PATCH,
            &format!("/_api/v1/repos/{fork_uid}"),
            &token,
            Some(r#"{"visibility":"public"}"#),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(visibility(&env, "alice/lib").await, Visibility::Public);

    let trail = gitquarry_core::storage::audit::list_recent_for(&env.ctx.backend(), &env.ctx.cipher, "alice/lib")
        .await
        .unwrap();
    let detail = trail
        .iter()
        .find(|entry| entry.action == "repo.set_conf")
        .and_then(|entry| entry.detail.as_deref());
    let changed = "visibility=private->public archived=false is_template=false description_changed=false";
    let expected = format!("by=token:{} {changed}", token.uid);
    assert_eq!(detail, Some(expected.as_str()));
}

#[tokio::test]
async fn adding_again_is_a_no_op_and_a_replayed_key_answers_the_first_time() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let token = env.seeded(&root.uid, "root", ADMIN).await;
    let made = env.create(&token, "made").await;
    let body = &add_body(&[made.as_str(), made.as_str()]);

    let first = env.call(Method::POST, ADD, &token, Some(body), Some("k-1")).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert_eq!(json(&first)["repos"].as_array().unwrap().len(), 1, "repeats are folded");
    assert_eq!(json(&first)["repos"][0]["added"], true);

    let replay = env.call(Method::POST, ADD, &token, Some(body), Some("k-1")).await;
    assert_eq!(replay.headers[idempotency::REPLAYED_HEADER], "true");
    assert_eq!(replay.body, first.body);

    let again = env.add(&token, body).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert_eq!(json(&again)["repos"][0]["added"], false);
    assert_eq!(json(&again)["repos"][0]["ceiling"], "owner");
    assert_eq!(json(&again)["named"], 2);

    // A repo the token was given keeps its ceiling: adding it never raises it.
    let given = env.repo("root/given").await;
    let narrow = env
        .token(
            &root.uid,
            ADMIN,
            BTreeMap::from([(given.clone(), Permission::Reporter)]),
            BTreeMap::new(),
            Lifetime::Default,
        )
        .await;
    let page = env
        .add(&narrow, &json!({"repos": [given], "ceiling": "owner"}).to_string())
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["repos"][0]["added"], false);
    assert_eq!(json(&page)["repos"][0]["ceiling"], "reporter");
    assert_eq!(
        env.stored(&narrow).await.scopes.get(&given),
        Some(&Permission::Reporter)
    );
    assert_eq!(env.stored(&token).await.scopes.get(&made), Some(&Permission::Owner));
}

#[tokio::test]
async fn a_dry_run_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let token = env.seeded(&root.uid, "root", ADMIN).await;
    let made = env.create(&token, "made").await;

    let dry = env
        .call(
            Method::POST,
            &format!("{ADD}?dry_run=true"),
            &token,
            Some(&add_body(&[made.as_str()])),
            None,
        )
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    assert_eq!(json(&dry)["repos"][0]["added"], true);
    assert_eq!(json(&dry)["named"], 2);
    assert!(!env.stored(&token).await.scopes.contains_key(&made));

    let refused = env
        .call(
            Method::POST,
            &format!("{ADD}?dry_run=true"),
            &token,
            Some(&add_body(&[Uid::new().as_str()])),
            None,
        )
        .await;
    assert_eq!(code(&refused), "not_found");
}

#[tokio::test]
async fn the_caps_on_a_request_and_on_a_token_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let mut repos = BTreeMap::new();
    repos.insert(env.repo("root/seed").await, Permission::Owner);
    while repos.len() < MAX_REPOS_PER_TOKEN {
        repos.insert(Uid::new(), Permission::Owner);
    }
    let token = env
        .token(&root.uid, ADMIN, repos, BTreeMap::new(), Lifetime::Default)
        .await;
    let made = env.create(&token, "made").await;

    let page = env.add(&token, &add_body(&[made.as_str()])).await;
    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
    assert_eq!(code(&page), "token_scope_full");
    assert!(!env.stored(&token).await.scopes.contains_key(&made));

    let uids: Vec<String> = (0..33).map(|_| Uid::new().to_string()).collect();
    let body = json!({ "repos": uids }).to_string();
    let page = env.add(&token, &body).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert_eq!(code(&page), "invalid_parameter");

    for body in [
        r#"{"repos":[]}"#,
        r#"{"repos":"x"}"#,
        &json!({"repo": [made]}).to_string(),
    ] {
        let page = env.add(&token, body).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{body}: {}", page.body);
        assert_eq!(code(&page), "invalid_parameter", "{body}");
    }
}

#[tokio::test]
async fn a_revoked_or_expired_token_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let revoked = env.seeded(&root.uid, "root", ADMIN).await;
    let made = env.create(&revoked, "made").await;
    domain::pat::revoke(&env.ctx, &root.uid, revoked.uid.as_str(), false)
        .await
        .unwrap();
    let seed = env.repo("root/other").await;
    let expired = env
        .token(
            &root.uid,
            ADMIN,
            BTreeMap::from([(seed, Permission::Owner)]),
            BTreeMap::new(),
            Lifetime::Default,
        )
        .await;
    let (stale, etag) = PersonalAccessToken::get(env.ctx.backend().as_ref(), &env.ctx.cipher, expired.uid.as_str())
        .await
        .unwrap();
    let mut stale = stale.unwrap();
    stale.expires_at = Some(gitquarry_core::storage::audit::format_unix_secs(0));
    let _ = stale
        .put(env.ctx.backend().as_ref(), &env.ctx.cipher, etag.as_deref())
        .await
        .unwrap();

    for token in [&revoked, &expired] {
        let page = env.add(token, &add_body(&[made.as_str()])).await;
        assert_eq!(page.status, StatusCode::UNAUTHORIZED, "{}", page.body);
        assert_eq!(code(&page), "invalid_token");
    }
}

#[tokio::test]
async fn only_post_is_taken() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let token = env.seeded(&root.uid, "root", ADMIN).await;

    let page = env.call(Method::GET, ADD, &token, None, None).await;
    assert_eq!(page.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(code(&page), "method_not_allowed");
}

/// Otherwise the token would undo on its own what its owner took from it.
#[tokio::test]
async fn a_repo_the_owner_takes_off_a_token_is_not_added_back_by_it() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path());
    let root = env.admin("root").await;
    let token = env.seeded(&root.uid, "root", ADMIN).await;
    let made = env.create(&token, "tools").await;
    let add = json!({ "repos": [made] }).to_string();
    let page = env.add(&token, &add).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    let mut kept = env.stored(&token).await.scopes;
    kept.remove(&made);
    let change = domain::pat::Edit {
        repos: Some(kept.clone()),
        ..Default::default()
    };
    let refused = domain::pat::Widening::Refused;
    let outcome = domain::pat::edit(&env.ctx, &root.uid, token.uid.as_str(), &change, refused)
        .await
        .unwrap();
    assert!(matches!(outcome, domain::pat::EditOutcome::Edited(_)), "{outcome:?}");

    let page = env.add(&token, &add).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
    assert_eq!(env.stored(&token).await.scopes, kept);
}
