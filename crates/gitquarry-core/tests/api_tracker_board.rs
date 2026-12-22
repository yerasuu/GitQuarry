//! `/_api/v1/repos/{uid}/milestones…` and `/board…` as a client sees them,
//! through `api::router` with a real `gitquarry-tracker` behind it: the
//! gates, the milestone writes and the version they hold to, the board's
//! cards, and who the tracker and the audit log record.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::config::ApiSection;
use gitquarry_core::storage::audit;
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

    /// Opens a milestone and answers its number.
    async fn open_milestone(&self, bearer: &str, title: &str) -> u64 {
        let page = self.post("/milestones", bearer, json!({ "title": title })).await;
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

fn etag(page: &Page) -> String {
    page.headers[header::ETAG].to_str().unwrap().to_string()
}

fn numbers(page: &Page) -> Vec<u64> {
    json(page)["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["number"].as_u64().unwrap())
        .collect()
}

async fn trail(fx: &Fixture) -> Vec<(String, String, String)> {
    audit::list_recent(&fx.ctx.backend, &fx.ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .map(|e| (e.actor, e.action, e.target))
        .collect()
}

#[tokio::test]
async fn gates_answer_in_order() {
    let fx = fixture(true).await;
    for path in ["/milestones"] {
        let page = fx.call(Method::GET, path, None, None, None).await;
        assert_eq!(page.status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(code(&page), "unauthenticated");
    }

    let repo_only = fx.token("alice", &[ApiScope::RepoAdmin]).await;
    for path in ["/milestones"] {
        assert_eq!(fx.get(path, &repo_only).await.status, StatusCode::FORBIDDEN, "{path}");
    }

    let read = fx.token("alice", &[ApiScope::TrackerRead]).await;
    let page = fx.post("/milestones", &read, json!({ "title": "x" })).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    let bob = fx.token("bob", &[ApiScope::TrackerWrite]).await;
    let page = fx.post("/milestones", &bob, json!({ "title": "x" })).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(fx.get("/milestones", &bob).await.status, StatusCode::OK);

    let eve = fx.token("eve", &[ApiScope::TrackerWrite]).await;
    for path in ["/milestones"] {
        assert_eq!(fx.get(path, &eve).await.status, StatusCode::NOT_FOUND, "{path}");
    }

    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    for path in ["/milestones/7", "/milestones/007", "/milestones/0", "/milestones/x"] {
        let page = fx.get(path, &alice).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{path}: {}", page.body);
        assert_eq!(code(&page), "not_found");
    }
}

#[tokio::test]
async fn without_a_tracker_a_readable_repo_is_unavailable_and_an_unreadable_one_not_found() {
    let fx = fixture(false).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    for page in [
        fx.get("/milestones", &alice).await,
        fx.get("/milestones/1", &alice).await,
        fx.post("/milestones", &alice, json!({ "title": "x" })).await,
    ] {
        assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{}", page.body);
        assert_eq!(code(&page), "tracker_unavailable");
    }
    let eve = fx.token("eve", &[ApiScope::TrackerWrite]).await;
    assert_eq!(fx.get("/milestones", &eve).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_milestone_is_opened_edited_under_its_version_closed_and_reopened() {
    let fx = fixture(true).await;
    let dave = fx.token("dave", &[ApiScope::TrackerWrite]).await;

    let page = fx
        .post("/milestones", &dave, json!({ "title": "x", "actor": "alice" }))
        .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    for bad in [
        json!({ "title": "" }),
        json!({ "title": "x", "due_date": "tomorrow" }),
        json!({ "title": "x", "due_date": "2027-03-01", "start_date": "2027-04-01" }),
    ] {
        let page = fx.post("/milestones", &dave, bad).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
        assert_eq!(code(&page), "invalid_parameter");
    }

    let page = fx
        .post(
            "/milestones",
            &dave,
            json!({ "title": " v1 ", "description": "first", "due_date": "2099-01-31" }),
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let made = json(&page);
    let number = made["number"].as_u64().unwrap();
    assert_eq!(made["title"], "v1");
    assert_eq!(made["status"], "open");
    assert_eq!(made["due_date"], "2099-01-31");
    assert!(made["start_date"].is_null());
    assert_eq!(made["uid"], number);
    let location = format!("/_api/v1/repos/{}/milestones/{number}", fx.repo);
    assert_eq!(page.headers[header::LOCATION], location.as_str());
    assert!(
        trail(&fx)
            .await
            .contains(&("dave".into(), "milestone.create".into(), format!("alice/proj#{number}")))
    );

    let path = format!("/milestones/{number}");
    let page = fx.get(&path, &dave).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let read = etag(&page);

    let page = fx
        .patch(
            &path,
            &dave,
            json!({ "title": "v1.0", "start_date": "2098-12-01" }),
            Some(&read),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let edited = json(&page);
    assert_eq!(edited["title"], "v1.0");
    assert_eq!(edited["description"], "first", "a field not sent stays as stored");
    assert_eq!(edited["due_date"], "2099-01-31");
    assert_eq!(edited["start_date"], "2098-12-01");
    let fresh = etag(&page);
    assert_ne!(fresh, read);

    // The tag read before that edit no longer names the stored version.
    let page = fx.patch(&path, &dave, json!({ "title": "late" }), Some(&read)).await;
    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
    assert_eq!(code(&page), "edit_conflict");
    assert_eq!(json(&fx.get(&path, &dave).await)["title"], "v1.0");
    let page = fx
        .patch(&path, &dave, json!({ "title": "x" }), Some("\"not-ours!\""))
        .await;
    assert_eq!(page.status, StatusCode::PRECONDITION_FAILED, "{}", page.body);

    // `null` clears a date; without `If-Match` it holds to the version it read.
    let page = fx
        .patch(&path, &dave, json!({ "due_date": null, "start_date": null }), None)
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(json(&page)["due_date"].is_null());
    let page = fx.patch(&path, &dave, json!({ "author": "bob" }), None).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);

    let page = fx.post(&format!("{path}/close"), &dave, json!({})).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["status"], "closed");
    let page = fx.post(&format!("{path}/close"), &dave, json!({})).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    let page = fx.post(&format!("{path}/reopen"), &dave, json!({})).await;
    assert_eq!(json(&page)["status"], "open", "{}", page.body);

    let page = fx.post(&format!("{path}/close?dry_run=true"), &dave, json!({})).await;
    assert_eq!(json(&page)["status"], "closed", "{}", page.body);
    assert_eq!(
        json(&fx.get(&path, &dave).await)["status"],
        "open",
        "a dry run writes nothing"
    );

    let log = trail(&fx).await;
    for action in ["milestone.edit", "milestone.close", "milestone.reopen"] {
        assert!(
            log.contains(&("dave".into(), action.into(), format!("alice/proj#{number}"))),
            "{action}: {log:?}"
        );
    }
}

#[tokio::test]
async fn milestones_are_listed_by_status_in_capped_pages() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let mut opened = Vec::new();
    for title in ["a", "b", "c"] {
        opened.push(fx.open_milestone(&alice, title).await);
    }
    fx.post(&format!("/milestones/{}/close", opened[0]), &alice, json!({}))
        .await;

    assert_eq!(
        fx.get("/milestones?limit=1000", &alice).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        fx.get("/milestones?status=later", &alice).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(numbers(&fx.get("/milestones?status=closed", &alice).await), [opened[0]]);

    let all = fx.get("/milestones?status=all&limit=2", &alice).await;
    assert_eq!(all.status, StatusCode::OK, "{}", all.body);
    assert_eq!(numbers(&all).len(), 2);
    let cursor = json(&all)["next_cursor"].as_str().unwrap().to_string();
    let rest = fx
        .get(&format!("/milestones?status=all&limit=2&cursor={cursor}"), &alice)
        .await;
    assert_eq!(numbers(&rest).len(), 1);
    assert!(json(&rest)["next_cursor"].is_null());

    let page = fx.get(&format!("/milestones?limit=2&cursor={cursor}"), &alice).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert_eq!(code(&page), "invalid_cursor");
    assert_eq!(numbers(&fx.get("/milestones", &alice).await).len(), 2);
}

#[tokio::test]
async fn the_milestone_schema_holds_the_fields_an_answer_sends() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let number = fx.open_milestone(&alice, "v1").await;
    let app = axum::Router::new()
        .merge(api::router(&fx.ctx))
        .with_state(Arc::clone(&fx.ctx));
    let request = Request::get("/_api/v1/openapi.json")
        .header(header::HOST, "gq.example")
        .header(header::AUTHORIZATION, &alice)
        .body(Body::empty())
        .unwrap();
    let spec: Value = serde_json::from_str(&send(&app, request).await.body).unwrap();
    let schemas = &spec["components"]["schemas"];
    let names = |object: &Value| -> Vec<String> {
        let mut names: Vec<String> = object.as_object().unwrap().keys().cloned().collect();
        names.sort();
        names
    };
    let fields = |schema: &Value| -> Vec<String> {
        let mut all = Vec::new();
        for part in schema["allOf"].as_array().unwrap() {
            let part = match part["$ref"].as_str() {
                Some(r) => &schemas[r.rsplit('/').next().unwrap()],
                None => part,
            };
            all.extend(names(&part["properties"]));
        }
        all.sort();
        all
    };
    let milestone = json(&fx.get(&format!("/milestones/{number}"), &alice).await);
    assert_eq!(fields(&schemas["Milestone"]), names(&milestone));
}
