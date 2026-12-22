//! `/_api/v1/repos/{uid}/tracker` as a client sees it, through `api::router`
//! with a real `gitquarry-tracker` behind it: the token, its `tracker:*`
//! scope, the repo's access rules and the tracker being there at all, each
//! answered with its own code.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::app::{AppContext, TrackerLink};
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, account, send};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Which tracker the instance has.
enum Tracker {
    /// A real one, over the instance's own bucket.
    Live,
    /// No `[tracker]`.
    Absent,
    /// Configured, on a port nothing listens on.
    Down,
}

/// `alice`'s private `alice/proj`, where `bob` is a reporter and `eve` has
/// nothing.
struct Fixture {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    repo: Uid,
}

async fn fixture(tracker: Tracker) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = gitquarry_test_support::ctx(dir.path());
    let link = match tracker {
        Tracker::Live => Some(gitquarry_test_support::spawn_tracker(&base).await.1),
        Tracker::Absent => None,
        Tracker::Down => Some(dead_link().await),
    };
    let ctx = Arc::new(AppContext { tracker: link, ..base });
    for user in ["alice", "bob", "eve"] {
        account(&ctx, user, None).await;
    }
    let repo = gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    gitquarry_core::domain::repo::set_permission(&ctx, &repo.uid, "bob", Some(Permission::Reporter), Locale::En)
        .await
        .unwrap();
    Fixture {
        _dir: dir,
        ctx,
        repo: repo.uid,
    }
}

async fn dead_link() -> TrackerLink {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    TrackerLink {
        base_url: format!("http://{addr}"),
        internal_token: "unused".to_string(),
        http: reqwest::Client::new(),
    }
}

impl Fixture {
    async fn token(&self, username: &str, scopes: &[ApiScope]) -> String {
        let (user, _) = gitquarry_core::auth::access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, username)
            .await
            .unwrap();
        let grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            paths: BTreeMap::new(),
        };
        let repos = BTreeMap::from([(self.repo.clone(), Permission::Owner)]);
        let secret = pat::create_api(&self.ctx, &user.unwrap().uid, "agent", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap()
            .1;
        format!("Bearer {secret}")
    }

    async fn status(&self, bearer: Option<&str>) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let mut request =
            Request::get(format!("/_api/v1/repos/{}/tracker", self.repo)).header(header::HOST, "gq.example");
        if let Some(bearer) = bearer {
            request = request.header(header::AUTHORIZATION, bearer);
        }
        send(&app, request.body(Body::empty()).unwrap()).await
    }
}

fn code(page: &Page) -> String {
    let body: Value = serde_json::from_str(&page.body).unwrap();
    body["code"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_tracker_scope_reads_the_repos_tracker() {
    let fx = fixture(Tracker::Live).await;

    let read = fx.token("alice", &[ApiScope::TrackerRead]).await;
    let page = fx.status(Some(&read)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body: Value = serde_json::from_str(&page.body).unwrap();
    assert_eq!(body["repo_uid"], fx.repo.as_str());
    assert_eq!(body["permission"], "reporter");
    assert_eq!(body["can"], serde_json::json!(["read"]));

    let write = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let page = fx.status(Some(&write)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body: Value = serde_json::from_str(&page.body).unwrap();
    assert_eq!(body["permission"], "developer");
    assert_eq!(body["can"], serde_json::json!(["read", "write"]));

    // The owner's own permission still caps the token's.
    let bob = fx.token("bob", &[ApiScope::TrackerWrite]).await;
    let page = fx.status(Some(&bob)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body: Value = serde_json::from_str(&page.body).unwrap();
    assert_eq!(body["permission"], "reporter");
}

#[tokio::test]
async fn no_token_is_unauthenticated() {
    let fx = fixture(Tracker::Live).await;
    let page = fx.status(None).await;
    assert_eq!(page.status, StatusCode::UNAUTHORIZED);
    assert_eq!(code(&page), "unauthenticated");
}

#[tokio::test]
async fn repo_scopes_dont_reach_the_tracker() {
    let fx = fixture(Tracker::Live).await;
    let bearer = fx.token("alice", &[ApiScope::RepoAdmin]).await;
    let page = fx.status(Some(&bearer)).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(code(&page), "forbidden");
}

#[tokio::test]
async fn a_private_repo_its_owner_cant_read_is_not_found() {
    let fx = fixture(Tracker::Live).await;
    let bearer = fx.token("eve", &[ApiScope::TrackerWrite]).await;
    let page = fx.status(Some(&bearer)).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
    assert_eq!(code(&page), "not_found");
}

#[tokio::test]
async fn no_tracker_is_tracker_unavailable() {
    for fx in [fixture(Tracker::Absent).await, fixture(Tracker::Down).await] {
        let bearer = fx.token("alice", &[ApiScope::TrackerRead]).await;
        let page = fx.status(Some(&bearer)).await;
        assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{}", page.body);
        assert_eq!(code(&page), "tracker_unavailable");
    }
}

#[tokio::test]
async fn a_repo_it_cant_read_is_not_found_even_without_a_tracker() {
    let fx = fixture(Tracker::Absent).await;
    let bearer = fx.token("eve", &[ApiScope::TrackerRead]).await;
    let page = fx.status(Some(&bearer)).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
}
