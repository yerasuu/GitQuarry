//! `/_api/v1/repos/{uid}/issues/{number}/timeline` as a client sees it, through
//! `api::router` with a real `gitquarry-tracker` behind it: the gates, comments
//! and events merged in order, and the cursor across them.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::config::ApiSection;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, account, send, serve_core_tracker_api, spawn_tracker};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

/// `alice`'s private `alice/proj`, where `dave` is a developer, `bob` a
/// reporter and `eve` nothing.
struct Fixture {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    repo: Uid,
}

async fn fixture(tracker: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let section = ApiSection {
        requests_per_minute: 1200,
        ..ApiSection::default()
    };
    let base = AppContext {
        api_limits: ApiLimits::new(&section),
        ..gitquarry_test_support::ctx(dir.path())
    };
    let (link, port) = if tracker {
        let (_, link, port) = spawn_tracker(&base).await;
        (Some(link), Some(port))
    } else {
        (None, None)
    };
    let ctx = Arc::new(AppContext { tracker: link, ..base });
    if let Some(port) = port {
        serve_core_tracker_api(Arc::clone(&ctx), port).await;
    }
    for user in ["alice", "bob", "dave", "eve"] {
        account(&ctx, user, None).await;
    }
    let repo = gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    for (user, permission) in [("bob", Permission::Reporter), ("dave", Permission::Developer)] {
        gitquarry_core::domain::repo::set_permission(&ctx, &repo.uid, user, Some(permission), Locale::En)
            .await
            .unwrap();
    }
    Fixture {
        _dir: dir,
        ctx,
        repo: repo.uid,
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

    /// `path` is under the repo, `/issues…`.
    async fn call(
        &self,
        method: Method,
        path: &str,
        bearer: Option<&str>,
        body: Option<Value>,
        if_match: Option<&str>,
    ) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/_api/v1/repos/{}{path}", self.repo))
            .header(header::HOST, "gq.example");
        if let Some(bearer) = bearer {
            request = request.header(header::AUTHORIZATION, bearer);
        }
        if let Some(tag) = if_match {
            request = request.header(header::IF_MATCH, tag);
        }
        let body = match body {
            Some(body) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        send(&app, request.body(body).unwrap()).await
    }

    async fn get(&self, path: &str, bearer: &str) -> Page {
        self.call(Method::GET, path, Some(bearer), None, None).await
    }

    async fn post(&self, path: &str, bearer: &str, body: Value) -> Page {
        self.call(Method::POST, path, Some(bearer), Some(body), None).await
    }

    async fn patch(&self, path: &str, bearer: &str, body: Value, if_match: Option<&str>) -> Page {
        self.call(Method::PATCH, path, Some(bearer), Some(body), if_match).await
    }

    /// Files an issue and answers its number.
    async fn file(&self, bearer: &str, title: &str, body: &str) -> u64 {
        let page = self
            .post("/issues", bearer, json!({ "title": title, "body": body }))
            .await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        json(&page)["number"].as_u64().unwrap()
    }
}

fn json(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap_or_else(|e| panic!("{e}: {}", page.body))
}

fn code(page: &Page) -> String {
    json(page)["code"].as_str().unwrap().to_string()
}

/// `kind` and, for an event, its `type`, of each entry in order.
fn shape(page: &Page) -> Vec<String> {
    json(page)["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| match entry["kind"].as_str().unwrap() {
            "comment" => "comment".to_string(),
            _ => entry["type"].as_str().unwrap().to_string(),
        })
        .collect()
}

#[tokio::test]
async fn gates_answer_in_order() {
    let fx = fixture(true).await;
    let page = fx.call(Method::GET, "/issues/1/timeline", None, None, None).await;
    assert_eq!(page.status, StatusCode::UNAUTHORIZED);

    let repo_only = fx.token("alice", &[ApiScope::RepoAdmin]).await;
    let page = fx.get("/issues/1/timeline", &repo_only).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);

    let eve = fx.token("eve", &[ApiScope::TrackerRead]).await;
    let page = fx.get("/issues/1/timeline", &eve).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);

    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    for path in ["/issues/7/timeline", "/issues/007/timeline", "/issues/0/timeline"] {
        let page = fx.get(path, &alice).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{path}: {}", page.body);
        assert_eq!(code(&page), "not_found");
    }

    let bare = fixture(false).await;
    let alice = bare.token("alice", &[ApiScope::TrackerRead]).await;
    let page = bare.get("/issues/1/timeline", &alice).await;
    assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{}", page.body);
    assert_eq!(code(&page), "tracker_unavailable");
}

#[tokio::test]
async fn events_and_comments_come_merged_in_order() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let bob = fx.token("bob", &[ApiScope::TrackerRead]).await;
    let number = fx.file(&alice, "bug", "").await;
    let one = format!("/issues/{number}");
    let comments = format!("{one}/comments");
    fx.post(&comments, &alice, json!({ "body": "first" })).await;
    fx.patch(&one, &alice, json!({ "title": "renamed bug" }), None).await;
    fx.post(&comments, &alice, json!({ "body": "second" })).await;
    let page = fx.post(&format!("{one}/close"), &alice, json!({})).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    let page = fx.get(&format!("{one}/timeline"), &bob).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(shape(&page), ["comment", "renamed", "comment", "closed"]);
    let timeline = json(&page);
    assert_eq!(timeline["partial"], false);
    assert!(timeline["next_cursor"].is_null());
    let items = timeline["items"].as_array().unwrap();
    let ids: Vec<&str> = items.iter().map(|e| e["id"].as_str().unwrap()).collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "{ids:?}");
    assert_eq!(items[0]["actor"], "alice");
    assert_eq!(items[0]["body"], "first");
    assert!(items[0]["etag"].is_string());
    assert_eq!(items[1]["actor"], "alice");
    assert_eq!(items[1]["from"], "bug");
    assert_eq!(items[1]["to"], "renamed bug");
    assert!(items[1].get("body").is_none());
}

#[tokio::test]
async fn the_cursor_walks_the_merged_list() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let number = fx.file(&alice, "bug", "").await;
    let one = format!("/issues/{number}");
    fx.post(&format!("{one}/comments"), &alice, json!({ "body": "first" }))
        .await;
    fx.patch(&one, &alice, json!({ "title": "renamed" }), None).await;
    fx.post(&format!("{one}/comments"), &alice, json!({ "body": "second" }))
        .await;
    fx.post(&format!("{one}/close"), &alice, json!({})).await;

    let timeline = format!("{one}/timeline");
    let all = shape(&fx.get(&timeline, &alice).await);
    assert_eq!(all.len(), 4);
    let mut walked = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let path = match &cursor {
            Some(cursor) => format!("{timeline}?limit=3&cursor={cursor}"),
            None => format!("{timeline}?limit=3"),
        };
        let page = fx.get(&path, &alice).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        walked.extend(shape(&page));
        pages += 1;
        cursor = json(&page)["next_cursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(pages, 2);
    assert_eq!(walked, all);
}

#[tokio::test]
async fn a_cursor_of_another_issue_is_refused() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let first = fx.file(&alice, "one", "").await;
    let second = fx.file(&alice, "two", "").await;
    for number in [first, second] {
        for body in ["a", "b"] {
            fx.post(&format!("/issues/{number}/comments"), &alice, json!({ "body": body }))
                .await;
        }
    }
    let page = fx.get(&format!("/issues/{first}/timeline?limit=1"), &alice).await;
    let cursor = json(&page)["next_cursor"].as_str().unwrap().to_string();
    let page = fx
        .get(&format!("/issues/{second}/timeline?limit=1&cursor={cursor}"), &alice)
        .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert_eq!(code(&page), "invalid_cursor");
    let page = fx.get(&format!("/issues/{first}/timeline?cursor=junk"), &alice).await;
    assert_eq!(code(&page), "invalid_cursor");
}
