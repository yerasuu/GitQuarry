//! `POST /_api/v1/batch` as a client sees it, through `api::router`: each
//! entry is what its `GET` answers the same token on its own, a read that
//! fails or is refused fails alone, and a batch costs its token what its
//! reads would.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::config::ApiSection;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::{Page, Work, account, git, send};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

struct Fixture {
    ctx: Arc<AppContext>,
    owner: Uid,
    repo: Uid,
    /// `bob/other`, which no token here names.
    foreign: Uid,
    _work: Work,
}

/// `alice/proj` with `main` and a `topic` branch one commit ahead, and
/// `bob/other`.
async fn fixture(dir: &Path, section: ApiSection) -> Fixture {
    let ctx = Arc::new(AppContext {
        api_limits: ApiLimits::new(&section),
        ..gitquarry_test_support::ctx(dir)
    });
    let alice = account(&ctx, "alice", None).await;
    account(&ctx, "bob", None).await;
    let resolved = gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let foreign = gitquarry_core::domain::repo::create(&ctx, "bob/other", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
        .uid;
    let work = Work::new().await;
    let base = work
        .commit(&[("README.md", "hello\n"), ("src/lib.rs", "fn a() {}\n")], "first")
        .await;
    git(work.path(), &["tag", "v1.0"]).await;
    let big: String = (1..=2000).map(|n| format!("line {n:04} of the big file\n")).collect();
    work.commit(&[("big.txt", big.as_str())], "second").await;
    git(work.path(), &["checkout", "-q", "-b", "topic", &base]).await;
    work.commit(&[("src/topic.rs", "fn t() {}\n")], "add topic").await;
    git(work.path(), &["checkout", "-q", "main"]).await;
    work.push(&resolved, "refs/heads/main").await;
    Fixture {
        ctx,
        owner: alice.uid,
        repo: resolved.uid,
        foreign,
        _work: work,
    }
}

fn generous() -> ApiSection {
    ApiSection {
        requests_per_minute: 1200,
        ..ApiSection::default()
    }
}

impl Fixture {
    /// A bearer for a token of alice's over `alice/proj` with every repo
    /// scope, confined to `paths` when there are any.
    async fn token(&self, paths: &[&str]) -> String {
        let mut grant = ApiGrant {
            scopes: [ApiScope::RepoRead, ApiScope::RepoWrite, ApiScope::RepoAdmin]
                .into_iter()
                .collect(),
            paths: BTreeMap::new(),
        };
        if !paths.is_empty() {
            let paths: BTreeSet<String> = paths.iter().map(|p| p.to_string()).collect();
            grant.paths.insert(self.repo.clone(), paths);
        }
        let repos = BTreeMap::from([(self.repo.clone(), Permission::Owner)]);
        let secret = domain::pat::create_api(&self.ctx, &self.owner, "agent", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap()
            .1;
        format!("Bearer {secret}")
    }

    async fn call(&self, method: Method, uri: &str, bearer: Option<&str>, body: Option<Vec<u8>>) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "git.example.com");
        if let Some(bearer) = bearer {
            request = request.header(header::AUTHORIZATION, bearer);
        }
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        send(&app, request.body(Body::from(body.unwrap_or_default())).unwrap()).await
    }

    async fn get(&self, uri: &str, bearer: &str) -> Page {
        self.call(Method::GET, uri, Some(bearer), None).await
    }

    async fn post(&self, uri: &str, bearer: &str, body: &Value) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let request = Request::post(uri)
            .header(header::HOST, "git.example.com")
            .header(header::AUTHORIZATION, bearer)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        send(&app, request).await
    }

    /// The batch of `reads`, `(id, path)` each.
    async fn batch(&self, bearer: &str, reads: &[(&str, &str)]) -> Page {
        let requests: Vec<Value> = reads.iter().map(|(id, path)| json!({"id": id, "path": path})).collect();
        let body = json!({ "requests": requests }).to_string().into_bytes();
        self.call(Method::POST, "/_api/v1/batch", Some(bearer), Some(body))
            .await
    }

    fn at(&self, path: &str) -> String {
        format!("/_api/v1/repos/{}{path}", self.repo)
    }
}

fn body(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap_or_else(|e| panic!("{e}: {}", page.body))
}

/// The entries of a batch's answer, asserting the batch itself succeeded.
fn entries(page: &Page) -> Vec<Value> {
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    match body(page)["responses"].take() {
        Value::Array(entries) => entries,
        other => panic!("no responses: {other}"),
    }
}

/// Asserts that `entry` is what `page`, the same `GET` on its own, answered.
#[track_caller]
fn same_as(entry: &Value, page: &Page) {
    assert_eq!(entry["status"], page.status.as_u16(), "{entry}");
    assert_eq!(sealed(&entry["body"]), sealed(&body(page)), "{entry}");
    let etag = page.headers.get(header::ETAG).map(|v| v.to_str().unwrap());
    assert_eq!(entry["headers"]["etag"].as_str(), etag, "{entry}");
}

/// `answer` with its `next_cursor` set aside: a cursor is sealed afresh
/// on every answer, so two reads of one page never send the same bytes.
/// `whoami`'s `last_used_at` is set aside too, because every request
/// stamps it and two reads can straddle a second.
fn sealed(answer: &Value) -> Value {
    let mut answer = answer.clone();
    if let Some(cursor) = answer.get_mut("next_cursor").filter(|c| c.is_string()) {
        *cursor = json!("sealed");
    }
    if let Some(used) = answer.pointer_mut("/token/last_used_at").filter(|u| u.is_string()) {
        *used = json!("stamped");
    }
    answer
}

fn keys(object: &Value) -> BTreeSet<&str> {
    object.as_object().unwrap().keys().map(String::as_str).collect()
}

#[track_caller]
fn refused(entry: &Value, status: u16, code: &str) {
    assert_eq!(entry["status"], status, "{entry}");
    assert_eq!(entry["body"]["code"], code, "{entry}");
}

#[tokio::test]
async fn several_reads_answer_in_order_as_their_gets_would() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), generous()).await;
    let bearer = fx.token(&[]).await;
    let opened = fx
        .post(
            &fx.at("/merges"),
            &bearer,
            &json!({"source_branch": "topic", "target_branch": "main", "title": "Land topic"}),
        )
        .await;
    assert_eq!(opened.status, StatusCode::CREATED, "{}", opened.body);
    let released = fx
        .post(&fx.at("/releases"), &bearer, &json!({"tag": "v1.0", "title": "First"}))
        .await;
    assert_eq!(released.status, StatusCode::CREATED, "{}", released.body);
    // The create archives the tag in the background; the views below must
    // not race it.
    for _ in 0..600 {
        let view = body(&fx.get(&fx.at("/releases/v1.0"), &bearer).await);
        if view["assets"].as_array().unwrap().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let reads = [
        ("merge", fx.at("/merges/1")),
        ("tree", fx.at("/tree?path=src")),
        ("readme", fx.at("/blob?path=README.md&rev=v1.0")),
        ("release", fx.at("/releases/v1.0")),
        ("repo", fx.at("")),
        ("log", fx.at("/commits?limit=1")),
        ("me", "/_api/v1/whoami".to_string()),
    ];
    let page = fx
        .batch(
            &bearer,
            &reads.iter().map(|(id, p)| (*id, p.as_str())).collect::<Vec<_>>(),
        )
        .await;
    let answered = entries(&page);
    assert_eq!(answered.len(), reads.len());
    for ((id, path), entry) in reads.iter().zip(&answered) {
        assert_eq!(entry["id"], *id);
        assert_eq!(entry["status"], 200, "{id}: {entry}");
        same_as(entry, &fx.get(path, &bearer).await);
    }
    let spec = body(&fx.get("/_api/v1/openapi.json", &bearer).await);
    let schema = &spec["components"]["schemas"]["Batch"]["properties"];
    assert_eq!(keys(schema), keys(&body(&page)));
    assert_eq!(keys(&schema["responses"]["items"]["properties"]), keys(&answered[0]));
    assert!(answered[3]["headers"]["etag"].is_string());
    assert!(answered[0]["headers"]["ratelimit-remaining"].is_string());
    assert_eq!(answered[1]["body"]["path"], "src");
    assert_eq!(answered[2]["body"]["content"], "hello\n");
    assert_eq!(answered[1]["body"]["revision"], answered[5]["body"]["items"][0]["sha"]);
    assert_ne!(answered[2]["body"]["revision"], answered[1]["body"]["revision"]);
}

#[tokio::test]
async fn a_read_the_token_cannot_see_fails_alone_and_as_its_get_does() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), generous()).await;
    let bearer = fx.token(&[]).await;
    let foreign = format!("/_api/v1/repos/{}/tree", fx.foreign);
    let missing = format!("/_api/v1/repos/{}/tree", "0".repeat(32));
    let malformed = "/_api/v1/repos/not-a-uid/tree".to_string();
    let mine = fx.at("/tree");
    let page = fx
        .batch(
            &bearer,
            &[
                ("foreign", &foreign),
                ("mine", &mine),
                ("missing", &missing),
                ("malformed", &malformed),
            ],
        )
        .await;
    let answered = entries(&page);
    assert_eq!(answered[1]["status"], 200);
    for (entry, path) in [
        (&answered[0], &foreign),
        (&answered[2], &missing),
        (&answered[3], &malformed),
    ] {
        refused(entry, 404, "not_found");
        same_as(entry, &fx.get(path, &bearer).await);
        assert_eq!(entry["body"], answered[0]["body"], "{path}");
    }
}

#[tokio::test]
async fn a_path_confined_token_is_confined_inside_a_batch() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), generous()).await;
    let confined = fx.token(&["src"]).await;
    let reads = [
        ("inside", fx.at("/blob?path=src/lib.rs")),
        ("outside", fx.at("/blob?path=README.md")),
        ("root", fx.at("/tree")),
        ("subtree", fx.at("/tree?path=src")),
    ];
    let page = fx
        .batch(
            &confined,
            &reads.iter().map(|(id, p)| (*id, p.as_str())).collect::<Vec<_>>(),
        )
        .await;
    let answered = entries(&page);
    let statuses: Vec<u64> = answered.iter().map(|e| e["status"].as_u64().unwrap()).collect();
    assert_eq!(statuses, [200, 403, 403, 200]);
    for ((_, path), entry) in reads.iter().zip(&answered) {
        same_as(entry, &fx.get(path, &confined).await);
    }
}

#[tokio::test]
async fn reads_a_batch_does_not_run_get_their_own_error() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), generous()).await;
    let bearer = fx.token(&[]).await;
    let refusals = [
        ("nested", "/_api/v1/batch".to_string(), 400, "invalid_parameter"),
        ("write", fx.at("/merges/1/merge"), 405, "method_not_allowed"),
        ("asset", fx.at("/releases/v1.0/assets/a.zip"), 400, "invalid_parameter"),
        ("no_route", "/_api/v1/nope".to_string(), 404, "not_found"),
        ("param", fx.at("/tree?path=src&dry_run=true"), 400, "invalid_parameter"),
        ("twice", fx.at("/tree?path=src&path=."), 400, "invalid_parameter"),
        (
            "host",
            "http://evil.example/_api/v1/whoami".to_string(),
            400,
            "invalid_parameter",
        ),
        (
            "relative",
            "//evil.example/_api/v1/whoami".to_string(),
            400,
            "invalid_parameter",
        ),
        ("outside", "/_new".to_string(), 400, "invalid_parameter"),
        (
            "dots",
            "/_api/v1/repos/../../_new".to_string(),
            400,
            "invalid_parameter",
        ),
        (
            "encoded",
            format!("/_api/v1/repos/%2E%2e/{}/tree", fx.repo),
            400,
            "invalid_parameter",
        ),
        (
            "broken",
            "/_api/v1/repos/%zz/tree".to_string(),
            400,
            "invalid_parameter",
        ),
        ("empty", "/_api/v1/whoami/".to_string(), 400, "invalid_parameter"),
        ("index", "/_api/v1".to_string(), 400, "invalid_parameter"),
        ("space", "/_api/v1/who ami".to_string(), 400, "invalid_parameter"),
    ];
    let mut reads: Vec<(&str, &str)> = refusals.iter().map(|(id, p, _, _)| (*id, p.as_str())).collect();
    reads.push(("me", "/_api/v1/whoami"));
    let page = fx.batch(&bearer, &reads).await;
    let answered = entries(&page);
    for ((id, _, status, code), entry) in refusals.iter().zip(&answered) {
        assert_eq!(entry["id"], *id);
        refused(entry, *status, code);
    }
    assert_eq!(answered.last().unwrap()["status"], 200);
    // Neither the write nor a nested batch ran.
    let merges = body(&fx.get(&fx.at("/merges"), &bearer).await);
    assert_eq!(merges["items"], json!([]));
}

#[tokio::test]
async fn a_batch_that_cannot_run_is_refused_whole() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), generous()).await;
    let bearer = fx.token(&[]).await;
    let ids: Vec<String> = (0..21).map(|n| format!("r{n}")).collect();
    let too_many: Vec<(&str, &str)> = ids.iter().map(|id| (id.as_str(), "/_api/v1/whoami")).collect();
    let page = fx.batch(&bearer, &too_many).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert_eq!(body(&page)["code"], "invalid_parameter");
    let twenty = fx.batch(&bearer, &too_many[..20]).await;
    assert_eq!(entries(&twenty).len(), 20);

    let long_id = "x".repeat(65);
    let bodies = [
        json!({"requests": []}),
        json!({}),
        json!({"requests": [{"id": "a", "path": "/_api/v1/whoami", "method": "POST"}]}),
        json!({"requests": [{"id": "a", "path": "/_api/v1/whoami"}, {"id": "a", "path": "/_api/v1/whoami"}]}),
        json!({"requests": [{"id": "", "path": "/_api/v1/whoami"}]}),
        json!({"requests": [{"id": long_id, "path": "/_api/v1/whoami"}]}),
    ];
    for sent in bodies {
        let page = fx
            .call(
                Method::POST,
                "/_api/v1/batch",
                Some(&bearer),
                Some(sent.to_string().into_bytes()),
            )
            .await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{sent}: {}", page.body);
        assert_eq!(body(&page)["code"], "invalid_parameter", "{sent}");
    }

    let huge = json!({"requests": [{"id": "a", "path": format!("/_api/v1/whoami?{}", "x".repeat(70_000))}]});
    let page = fx
        .call(
            Method::POST,
            "/_api/v1/batch",
            Some(&bearer),
            Some(huge.to_string().into_bytes()),
        )
        .await;
    assert_eq!(page.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", page.body);
    assert_eq!(body(&page)["code"], "request_too_large");

    let one = json!({"requests": [{"id": "a", "path": "/_api/v1/whoami"}]}).to_string();
    let page = fx
        .call(
            Method::POST,
            "/_api/v1/batch?dry_run=true",
            Some(&bearer),
            Some(one.clone().into_bytes()),
        )
        .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    let page = fx
        .call(Method::POST, "/_api/v1/batch", None, Some(one.into_bytes()))
        .await;
    assert_eq!(page.status, StatusCode::UNAUTHORIZED, "{}", page.body);
    let page = fx.call(Method::GET, "/_api/v1/batch", Some(&bearer), None).await;
    assert_eq!(page.status, StatusCode::METHOD_NOT_ALLOWED, "{}", page.body);
}

#[tokio::test]
async fn each_read_costs_one_request_of_the_tokens_rate() {
    let dir = tempfile::tempdir().unwrap();
    let section = ApiSection {
        requests_per_minute: 5,
        ..ApiSection::default()
    };
    let fx = fixture(dir.path(), section).await;
    let bearer = fx.token(&[]).await;
    let tree = fx.at("/tree");
    let reads = [("a", tree.as_str()), ("b", tree.as_str()), ("c", tree.as_str())];

    let first = fx.batch(&bearer, &reads).await;
    assert_eq!(first.headers["ratelimit-remaining"], "4");
    let answered = entries(&first);
    let remaining: Vec<&str> = answered
        .iter()
        .map(|e| e["headers"]["ratelimit-remaining"].as_str().unwrap())
        .collect();
    assert_eq!(remaining, ["3", "2", "1"]);

    let second = fx.batch(&bearer, &reads).await;
    assert_eq!(second.headers["ratelimit-remaining"], "0");
    for entry in entries(&second) {
        refused(&entry, 429, "rate_limited");
        assert!(entry["headers"]["retry-after"].is_string(), "{entry}");
    }

    let third = fx.batch(&bearer, &reads).await;
    assert_eq!(third.status, StatusCode::TOO_MANY_REQUESTS, "{}", third.body);
}

#[tokio::test]
async fn an_entry_past_the_response_cap_is_response_too_large() {
    let dir = tempfile::tempdir().unwrap();
    let section = ApiSection {
        requests_per_minute: 1200,
        max_response_bytes: 8192,
        ..ApiSection::default()
    };
    let fx = fixture(dir.path(), section).await;
    let bearer = fx.token(&[]).await;
    let big = fx.at("/blob?path=big.txt");
    let repo = fx.at("");
    let page = fx
        .batch(
            &bearer,
            &[
                ("big", &big),
                ("again", &big),
                ("small", &repo),
                ("spec", "/_api/v1/openapi.json"),
            ],
        )
        .await;
    assert!(page.body.len() <= 8192, "{}", page.body.len());
    let answered = entries(&page);
    assert_eq!(answered[0]["status"], 200);
    assert_eq!(answered[0]["body"]["truncated"], true);
    refused(&answered[1], 400, "response_too_large");
    same_as(&answered[2], &fx.get(&repo, &bearer).await);
    refused(&answered[3], 400, "response_too_large");
}
