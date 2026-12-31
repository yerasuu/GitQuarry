//! `/_api/v1/repos/{uid}/issues…` around a confidential issue, through
//! `api::router` with a real `gitquarry-tracker` behind it. A token sees one only
//! with `confidential_issues`, and then as its owner does; to any other, its
//! owner's rank aside, each endpoint answers for it as for a number that was
//! never filed.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_config::CONFIDENTIAL_READER_FLOOR;
use gitquarry_core::api;
use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::auth::token_permissions::{CATALOGUE, Level, Subject};
use gitquarry_core::config::ApiSection;
use gitquarry_core::migrations::raise_reader_floor;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{
    Page, account, send, serve_core_tracker_api, spawn_tracker, stored_by_names, stored_holding,
};
use gitquarry_tracker::storage::issues::{get_issue_unfiltered, list_issue_comments, put_issue};
use s3db::Cas;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

const CANARY: &str = "zanahoria";
/// Of the same length, so nothing but the number tells their answers apart.
const HIDDEN: u64 = 2;
const MISSING: u64 = 9;

/// `alice`'s private `alice/proj` with issues 1 to 3, of which [`HIDDEN`] is
/// confidential, has a comment and is read by `bob`, and a token of `alice`'s
/// that may do everything one could up to 0.8.0 on a repo. `dave` is a developer,
/// `bob` and `carol` are reporters.
struct Fixture {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    repo: Uid,
    bearer: String,
    comment: String,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let section = ApiSection {
        requests_per_minute: 1200,
        ..ApiSection::default()
    };
    let base = AppContext {
        api_limits: ApiLimits::new(&section),
        ..gitquarry_test_support::ctx(dir.path())
    };
    let (_, link, port) = spawn_tracker(&base).await;
    let ctx = Arc::new(AppContext {
        tracker: Some(link),
        ..base
    });
    serve_core_tracker_api(Arc::clone(&ctx), port).await;
    let alice = account(&ctx, "alice", None).await;
    let repo = gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
        .uid;
    for (name, permission) in [
        ("bob", Permission::Reporter),
        ("carol", Permission::Reporter),
        ("dave", Permission::Developer),
    ] {
        account(&ctx, name, None).await;
        grant_on(&ctx, &repo, name, permission).await;
    }
    let grant = ApiGrant {
        scopes: [ApiScope::TrackerWrite, ApiScope::RepoWrite].into(),
        ..ApiGrant::default()
    };
    let repos = BTreeMap::from([(repo.clone(), Permission::Owner)]);
    let secret = pat::create_api(&ctx, &alice.uid, "agent", repos, grant, Lifetime::Default)
        .await
        .unwrap()
        .unwrap()
        .1;
    let mut fx = Fixture {
        _dir: dir,
        ctx,
        repo,
        bearer: format!("Bearer {secret}"),
        comment: String::new(),
    };
    for title in ["one", CANARY, "three"] {
        let page = fx.post("/issues", json!({ "title": title, "body": title })).await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    }
    let page = fx.post("/issues/2/comments", json!({ "body": CANARY })).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    fx.comment = json(&page)["id"].as_str().unwrap().to_string();
    fx.hide().await;
    fx
}

async fn grant_on(ctx: &AppContext, repo: &Uid, name: &str, permission: Permission) {
    let set = gitquarry_core::domain::repo::set_permission(ctx, repo, name, Some(permission), Locale::En).await;
    assert_eq!(set.unwrap(), Cas::Ok);
}

async fn uid_of(ctx: &AppContext, name: &str) -> Uid {
    let found = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, name).await;
    found.unwrap().0.unwrap().uid
}

impl Fixture {
    /// A token of `name`'s with `levels`, up to `ceiling` on the repo, and its uid.
    async fn token(&self, name: &str, ceiling: Permission, levels: &[(Subject, Level)]) -> (Uid, String) {
        let grant = ApiGrant {
            permissions: levels.iter().copied().collect(),
            ..ApiGrant::default()
        };
        let repos = BTreeMap::from([(self.repo.clone(), ceiling)]);
        let owner = uid_of(&self.ctx, name).await;
        let (token, secret) = pat::create_api(&self.ctx, &owner, "other", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap();
        (token.uid, format!("Bearer {secret}"))
    }

    /// Whether `bearer` is shown [`HIDDEN`], once checked that the list and every
    /// read of it agree, and that what isn't shown is as [`MISSING`].
    async fn shows(&self, bearer: &str) -> bool {
        let get = async |path: String| self.call_as(bearer, Method::GET, &path, None).await;
        let listed = numbers(&get("/issues".to_string()).await).contains(&HIDDEN);
        for path in ["", "/comments", "/timeline", "/related"] {
            let hidden = get(format!("/issues/{HIDDEN}{path}")).await;
            let missing = get(format!("/issues/{MISSING}{path}")).await;
            assert_eq!(missing.status, StatusCode::NOT_FOUND, "{path}: {}", missing.body);
            let expected = if listed { StatusCode::OK } else { missing.status };
            assert_eq!(hidden.status, expected, "{path}: {}", hidden.body);
            if !listed {
                let as_missing = hidden.body.replace(&HIDDEN.to_string(), &MISSING.to_string());
                assert_eq!(as_missing, missing.body, "{path}");
            }
        }
        listed
    }

    async fn hide(&self) {
        let backend = self.ctx.backend();
        raise_reader_floor(backend.as_ref(), &self.ctx.cipher, CONFIDENTIAL_READER_FLOOR)
            .await
            .unwrap();
        let (issue, etag) = get_issue_unfiltered(backend.as_ref(), &self.ctx.cipher, &self.repo, HIDDEN)
            .await
            .unwrap();
        let mut issue = issue.unwrap();
        issue.confidential = true;
        issue.readers = vec![uid_of(&self.ctx, "bob").await];
        let put = put_issue(backend.as_ref(), &self.ctx.cipher, &self.repo, &issue, etag.as_deref()).await;
        assert_eq!(put.unwrap(), Cas::Ok);
    }

    /// `path` is under the repo, `/issues…`.
    async fn call(&self, method: Method, path: &str, body: Option<&Value>) -> Page {
        self.call_as(&self.bearer, method, path, body).await
    }

    async fn call_as(&self, bearer: &str, method: Method, path: &str, body: Option<&Value>) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let request = Request::builder()
            .method(method)
            .uri(format!("/_api/v1/repos/{}{path}", self.repo))
            .header(header::HOST, "gq.example")
            .header(header::AUTHORIZATION, bearer);
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        };
        send(&app, request.unwrap()).await
    }

    async fn get(&self, path: &str) -> Page {
        self.call(Method::GET, path, None).await
    }

    async fn post(&self, path: &str, body: Value) -> Page {
        self.call(Method::POST, path, Some(&body)).await
    }

    /// What `call` answers for [`HIDDEN`], once checked to be what it answers
    /// for [`MISSING`]. `N` stands for the number in `path` and `body`.
    async fn hidden_as_missing(&self, method: Method, path: &str, body: Option<&str>) -> Page {
        let ask = async |number: u64| {
            let number = number.to_string();
            let body = body.map(|body| serde_json::from_str(&body.replace('N', &number)).unwrap());
            self.call(method.clone(), &path.replace('N', &number), body.as_ref())
                .await
        };
        let (hidden, missing) = (ask(HIDDEN).await, ask(MISSING).await);
        let what = format!("{method} {path} {body:?}");
        assert_eq!(
            hidden.status, missing.status,
            "{what}: {} {}",
            hidden.body, missing.body
        );
        let as_missing = hidden
            .body
            .replace(&format!("#{HIDDEN}"), &format!("#{MISSING}"))
            .replace(&format!("issue {HIDDEN}"), &format!("issue {MISSING}"));
        assert_eq!(as_missing, missing.body, "{what}");
        assert_eq!(headers(&hidden), headers(&missing), "{what}");
        assert!(!hidden.body.contains(CANARY), "{what}: {}", hidden.body);
        hidden
    }
}

/// Those of the answer, without the ones that count the token's requests.
fn headers(page: &Page) -> Vec<(String, String)> {
    page.headers
        .iter()
        .filter(|(name, _)| !name.as_str().starts_with("ratelimit"))
        .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_string()))
        .collect()
}

fn json(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap_or_else(|e| panic!("{e}: {}", page.body))
}

fn numbers(page: &Page) -> Vec<u64> {
    json(page)["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| issue["number"].as_u64().unwrap())
        .collect()
}

#[tokio::test]
async fn every_read_of_it_is_not_found() {
    let fx = fixture().await;
    for path in ["", "/comments", "/comments?limit=1", "/timeline", "/related", "/merges"] {
        let page = fx
            .hidden_as_missing(Method::GET, &format!("/issues/N{path}"), None)
            .await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{path}: {}", page.body);
        assert_eq!(json(&page)["code"], "not_found", "{path}");
    }
}

#[tokio::test]
async fn no_page_of_the_list_nor_its_filters_tells_of_it() {
    let fx = fixture().await;
    for query in ["", "?status=open", "?q=sort:created-asc", "?q=sort:updated-desc"] {
        let page = fx.get(&format!("/issues{query}")).await;
        assert_eq!(page.status, StatusCode::OK, "{query}: {}", page.body);
        let mut listed = numbers(&page);
        listed.sort_unstable();
        assert_eq!(listed, [1, 3], "{query}");
        assert!(!page.body.contains(CANARY), "{query}: {}", page.body);
        assert_eq!(json(&page)["unreadable"], 0, "{query}");
    }
    assert_eq!(numbers(&fx.get(&format!("/issues?q={CANARY}")).await), [0; 0]);

    let first = fx.get("/issues?limit=1").await;
    assert_eq!(numbers(&first), [3]);
    let cursor = json(&first)["next_cursor"].as_str().unwrap().to_string();
    let last = fx.get(&format!("/issues?limit=1&cursor={cursor}")).await;
    assert_eq!(numbers(&last), [1]);
    assert_eq!(
        json(&last)["next_cursor"],
        Value::Null,
        "a page more than there is to show"
    );
}

#[tokio::test]
async fn every_write_to_it_is_not_found_and_leaves_it_as_it_was() {
    let fx = fixture().await;
    let backend = fx.ctx.backend();
    let stored = async || {
        let (_, etag) = get_issue_unfiltered(backend.as_ref(), &fx.ctx.cipher, &fx.repo, HIDDEN)
            .await
            .unwrap();
        let comments = list_issue_comments(&backend, &fx.ctx.cipher, &fx.repo, HIDDEN)
            .await
            .unwrap();
        (etag, comments.len())
    };
    let before = stored().await;
    let comment = format!("/issues/N/comments/{}", fx.comment);
    for (method, path, body) in [
        (Method::PATCH, "/issues/N", r#"{"title":"x"}"#),
        (Method::PATCH, "/issues/N", r#"{"parent":1}"#),
        (Method::POST, "/issues/N/close", "{}"),
        (Method::POST, "/issues/N/reopen", "{}"),
        (Method::POST, "/issues/N/comments", r#"{"body":"x"}"#),
        (Method::PATCH, &comment, r#"{"body":"x"}"#),
        (Method::DELETE, &comment, "{}"),
        (Method::POST, "/issues/N/related", r#"{"add":[1]}"#),
    ] {
        for dry_run in ["?dry_run=true", ""] {
            let page = fx
                .hidden_as_missing(method.clone(), &format!("{path}{dry_run}"), Some(body))
                .await;
            assert_eq!(
                page.status,
                StatusCode::NOT_FOUND,
                "{method} {path}{dry_run}: {}",
                page.body
            );
        }
    }
    let batch = r#"{"operations":[
        {"op":"edit","number":N,"title":"x"},
        {"op":"close","number":N},
        {"op":"reopen","number":N},
        {"op":"comment","number":N,"body":"x"}
    ]}"#;
    for path in ["/issues/batch?dry_run=true", "/issues/batch"] {
        let page = fx.hidden_as_missing(Method::POST, path, Some(batch)).await;
        for result in json(&page)["results"].as_array().unwrap() {
            assert_eq!(result["status"], 404, "{path}: {}", page.body);
        }
    }
    assert_eq!(stored().await, before);
}

const READS: &[(Subject, Level)] = &[
    (Subject::Issues, Level::Read),
    (Subject::ConfidentialIssues, Level::Read),
];

#[tokio::test]
async fn a_token_with_the_permission_is_shown_it_only_if_its_owner_is() {
    let fx = fixture().await;
    let writes = &[
        (Subject::Issues, Level::Write),
        (Subject::ConfidentialIssues, Level::Write),
    ];
    let issues = &[(Subject::Issues, Level::Write)];
    for (owner, ceiling, levels, shown) in [
        ("alice", Permission::Owner, READS, true),
        ("alice", Permission::Owner, writes, true),
        ("alice", Permission::Developer, READS, true),
        ("alice", Permission::Reporter, READS, false),
        ("alice", Permission::Owner, issues, false),
        ("dave", Permission::Owner, READS, true),
        ("dave", Permission::Owner, issues, false),
        ("carol", Permission::Owner, READS, false),
        ("bob", Permission::Owner, READS, true),
        ("bob", Permission::Reporter, READS, true),
        ("bob", Permission::Owner, issues, false),
    ] {
        let (_, bearer) = fx.token(owner, ceiling, levels).await;
        assert_eq!(fx.shows(&bearer).await, shown, "{owner} {ceiling:?} {levels:?}");
    }

    let alone = &[(Subject::ConfidentialIssues, Level::Write)];
    let (_, bearer) = fx.token("alice", Permission::Owner, alone).await;
    let page = fx.call_as(&bearer, Method::GET, "/issues/2", None).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert!(page.body.contains("issues:read"), "{}", page.body);
}

#[tokio::test]
async fn a_token_stops_being_shown_it_when_its_owner_is_no_longer_a_developer() {
    let fx = fixture().await;
    let (_, bearer) = fx.token("dave", Permission::Owner, READS).await;
    assert!(fx.shows(&bearer).await);
    grant_on(&fx.ctx, &fx.repo, "dave", Permission::Reporter).await;
    assert!(!fx.shows(&bearer).await);
}

#[tokio::test]
async fn no_permission_there_was_before_shows_it() {
    let fx = fixture().await;
    let (backend, cipher) = (fx.ctx.backend(), &fx.ctx.cipher);
    let plain = &[(Subject::Issues, Level::Read)];
    let (older, by_names) = fx.token("alice", Permission::Owner, plain).await;
    stored_by_names(backend.as_ref(), cipher, &older, &ApiScope::ALL).await;
    assert!(!fx.shows(&by_names).await);

    let (every, by_permissions) = fx.token("alice", Permission::Owner, plain).await;
    let others = CATALOGUE.iter().filter(|e| e.subject != Subject::ConfidentialIssues);
    let others: Vec<_> = others.map(|e| (e.subject, Level::Write)).collect();
    stored_holding(backend.as_ref(), cipher, &every, &others).await;
    assert!(!fx.shows(&by_permissions).await);
}

#[tokio::test]
async fn writing_to_it_takes_the_permission_to_write() {
    let fx = fixture().await;
    let reads = &[
        (Subject::Issues, Level::Write),
        (Subject::ConfidentialIssues, Level::Read),
    ];
    let writes = &[
        (Subject::Issues, Level::Write),
        (Subject::ConfidentialIssues, Level::Write),
    ];
    let (_, reader) = fx.token("alice", Permission::Owner, reads).await;
    let (_, writer) = fx.token("alice", Permission::Owner, writes).await;
    assert!(fx.shows(&reader).await);
    for (method, path, body, done) in [
        (
            Method::PATCH,
            "/issues/2",
            json!({ "title": "renamed" }),
            StatusCode::OK,
        ),
        (
            Method::POST,
            "/issues/2/comments",
            json!({ "body": "x" }),
            StatusCode::CREATED,
        ),
        (Method::POST, "/issues/2/close", json!({}), StatusCode::OK),
    ] {
        let refused = fx.call_as(&reader, method.clone(), path, Some(&body)).await;
        assert_eq!(refused.status, StatusCode::NOT_FOUND, "{path}: {}", refused.body);
        let written = fx.call_as(&writer, method, path, Some(&body)).await;
        assert_eq!(written.status, done, "{path}: {}", written.body);
    }
    let page = fx.call_as(&reader, Method::GET, "/issues/2", None).await;
    assert_eq!(json(&page)["title"], "renamed", "{}", page.body);
    assert!(!fx.shows(&fx.bearer).await, "still confidential");
}

#[tokio::test]
async fn whoami_says_the_token_has_the_permission() {
    let fx = fixture().await;
    let (_, bearer) = fx.token("alice", Permission::Owner, READS).await;
    let app = axum::Router::new()
        .merge(api::router(&fx.ctx))
        .with_state(Arc::clone(&fx.ctx));
    let request = Request::builder()
        .uri("/_api/v1/whoami")
        .header(header::HOST, "gq.example")
        .header(header::AUTHORIZATION, bearer)
        .body(Body::empty());
    let token = json(&send(&app, request.unwrap()).await)["token"].take();
    assert_eq!(
        token["permissions"],
        json!({ "issues": "read", "confidential_issues": "read" })
    );
    assert_eq!(token["class"], "sensitive");
}
