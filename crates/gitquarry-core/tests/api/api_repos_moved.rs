//! `GET /_api/v1/repos?full_name=` with a name the repo had before a move: a
//! token that reads the repo is redirected to the lookup of its new name, and
//! any other token gets what a name nobody ever had gets.

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission, User};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, account, send};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

const OLD: &str = "alice/proj";
const NEW: &str = "bob/moved";
/// A name no repo ever had, as long as [`OLD`].
const NEVER: &str = "alice/nope";

struct Env {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    uid: Uid,
    alice: User,
    rita: User,
    eve: User,
}

impl Env {
    /// alice's `visibility` [`OLD`], moved to bob's [`NEW`]. `rita` holds a
    /// grant on it, `eve` none.
    async fn with_moved_repo(visibility: Visibility) -> Env {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
        let alice = account(&ctx, "alice", None).await;
        let bob = account(&ctx, "bob", None).await;
        let rita = account(&ctx, "rita", None).await;
        let eve = account(&ctx, "eve", None).await;
        let owner = OwnerRef::User(alice.uid.clone());
        let created = repo::create(&ctx, OLD, None, Some(owner), None, visibility)
            .await
            .unwrap()
            .unwrap();
        let _ = repo::set_permission(&ctx, &created.uid, "rita", Some(Permission::Reporter), Locale::En)
            .await
            .unwrap();
        repo::rename(&ctx, &created, OLD, NEW, OwnerRef::User(bob.uid), None, Locale::En)
            .await
            .unwrap()
            .unwrap();
        Env {
            _dir: dir,
            uid: created.uid,
            ctx,
            alice,
            rita,
            eve,
        }
    }

    /// A token of `owner`'s with `scope`, naming `repo` with the highest ceiling.
    async fn token(&self, owner: &User, scope: ApiScope, repo: &Uid) -> String {
        let grant = ApiGrant {
            scopes: [scope].into_iter().collect(),
            paths: BTreeMap::new(),
        };
        let repos = BTreeMap::from([(repo.clone(), Permission::Owner)]);
        let created = pat::create_api(&self.ctx, &owner.uid, "agent", repos, grant, Lifetime::Default).await;
        format!("Bearer {}", created.unwrap().unwrap().1)
    }

    async fn call(&self, method: Method, uri: &str, bearer: &str, body: String) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "gq.example")
            .header(header::AUTHORIZATION, bearer)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        send(&app, request).await
    }

    async fn look_up(&self, full_name: &str, bearer: &str) -> Page {
        let uri = format!("/_api/v1/repos?limit=5&full_name={full_name}");
        self.call(Method::GET, &uri, bearer, String::new()).await
    }
}

/// `headers` without the ones each request counts on.
fn steady(headers: &HeaderMap) -> HeaderMap {
    let mut headers = headers.clone();
    headers.remove("ratelimit-remaining");
    headers.remove("ratelimit-reset");
    headers
}

#[tokio::test]
async fn a_token_that_reads_the_repo_is_redirected_from_its_former_name() {
    for visibility in [Visibility::Private, Visibility::Unlisted, Visibility::Public] {
        let env = Env::with_moved_repo(visibility).await;
        let bearer = env.token(&env.rita, ApiScope::RepoRead, &env.uid).await;

        let page = env.look_up(OLD, &bearer).await;
        assert_eq!(page.status, StatusCode::MOVED_PERMANENTLY, "{}", page.body);
        assert_eq!(page.location(), "/_api/v1/repos?limit=5&full_name=bob%2Fmoved");
        let body: Value = serde_json::from_str(&page.body).unwrap();
        assert_eq!(body, json!({ "full_name": NEW }));

        let landed = env.call(Method::GET, page.location(), &bearer, String::new()).await;
        assert_eq!(landed.status, StatusCode::OK, "{}", landed.body);
        let landed: Value = serde_json::from_str(&landed.body).unwrap();
        assert_eq!(landed["items"][0]["uid"], env.uid.as_str());
    }
}

/// A client may keep following a 301 it has stored after another repo takes
/// the former name.
#[tokio::test]
async fn a_redirect_from_the_former_name_is_not_to_be_stored() {
    let env = Env::with_moved_repo(Visibility::Public).await;
    let bearer = env.token(&env.rita, ApiScope::RepoRead, &env.uid).await;

    let page = env.look_up(OLD, &bearer).await;

    assert_eq!(page.status, StatusCode::MOVED_PERMANENTLY, "{}", page.body);
    assert_eq!(page.headers[header::CACHE_CONTROL], "no-store");
}

#[tokio::test]
async fn any_other_token_gets_the_answer_of_a_name_that_never_existed() {
    for visibility in [Visibility::Private, Visibility::Unlisted, Visibility::Public] {
        let env = Env::with_moved_repo(visibility).await;
        let elsewhere = repo::create(&env.ctx, "rita/own", None, None, None, Visibility::Private)
            .await
            .unwrap()
            .unwrap()
            .uid;
        for (who, bearer) in [
            (
                "a token that doesn't name it",
                env.token(&env.rita, ApiScope::RepoRead, &elsewhere).await,
            ),
            (
                "a token without a repo scope",
                env.token(&env.rita, ApiScope::TrackerRead, &env.uid).await,
            ),
            (
                "its former owner",
                env.token(&env.alice, ApiScope::RepoAdmin, &env.uid).await,
            ),
            ("a stranger", env.token(&env.eve, ApiScope::RepoRead, &env.uid).await),
        ] {
            let moved = env.look_up(OLD, &bearer).await;
            let never = env.look_up(NEVER, &bearer).await;
            assert_eq!(moved.status, StatusCode::OK, "{visibility:?}, {who}");
            assert_eq!(moved.status, never.status, "{visibility:?}, {who}");
            assert_eq!(moved.body, never.body, "{visibility:?}, {who}");
            assert_eq!(steady(&moved.headers), steady(&never.headers), "{visibility:?}, {who}");
        }
    }
}

#[tokio::test]
async fn a_batch_answers_the_redirect_as_the_entry_of_that_read() {
    let env = Env::with_moved_repo(Visibility::Private).await;
    let bearer = env.token(&env.rita, ApiScope::RepoRead, &env.uid).await;
    let reads = json!({ "requests": [{ "id": "old", "path": "/_api/v1/repos?full_name=alice/proj" }] });

    let page = env
        .call(Method::POST, "/_api/v1/batch", &bearer, reads.to_string())
        .await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let answer: Value = serde_json::from_str(&page.body).unwrap();
    let entry = &answer["responses"][0];
    assert_eq!(entry["status"], 301, "{answer}");
    assert_eq!(entry["headers"]["location"], "/_api/v1/repos?full_name=bob%2Fmoved");
    assert_eq!(entry["body"], json!({ "full_name": NEW }));
}

#[tokio::test]
async fn a_new_repo_under_the_former_name_is_the_one_found() {
    let env = Env::with_moved_repo(Visibility::Private).await;
    let owner = OwnerRef::User(env.alice.uid.clone());
    let successor = repo::create(&env.ctx, OLD, None, Some(owner), None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
        .uid;

    let bearer = env.token(&env.alice, ApiScope::RepoRead, &successor).await;
    let found: Value = serde_json::from_str(&env.look_up(OLD, &bearer).await.body).unwrap();
    assert_eq!(found["items"][0]["uid"], successor.as_str());

    let reader = env.token(&env.rita, ApiScope::RepoRead, &env.uid).await;
    let page = env.look_up(OLD, &reader).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
}
