//! `POST /_api/v1/repos/{uid}/issues/batch` as a client sees it, through
//! `api::router` with a real `gitquarry-tracker` behind it: results in the
//! order of the operations, each failing alone, the token's owner as the
//! only actor, one audit entry per write, and `dry_run` and
//! `Idempotency-Key` over the whole batch.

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
        let _ = gitquarry_core::domain::repo::set_permission(&ctx, &repo.uid, user, Some(permission), Locale::En)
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
        key: Option<&str>,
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
        if let Some(key) = key {
            request = request.header("idempotency-key", key);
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

    async fn batch(&self, bearer: &str, operations: Value) -> Page {
        let body = json!({ "operations": operations });
        self.call(Method::POST, "/issues/batch", Some(bearer), Some(body), None)
            .await
    }

    /// Files an issue on its own endpoint and answers its number.
    async fn file(&self, bearer: &str, title: &str) -> u64 {
        let page = self
            .call(
                Method::POST,
                "/issues",
                Some(bearer),
                Some(json!({ "title": title })),
                None,
            )
            .await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        json(&page)["number"].as_u64().unwrap()
    }

    /// `(action, target)` of every `issue.*` entry `actor` has in the audit log.
    async fn audited(&self, actor: &str) -> Vec<(String, String)> {
        let mut entries: Vec<(String, String)> = audit::list_recent(&self.ctx.backend, &self.ctx.cipher)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.actor == actor && e.action.starts_with("issue."))
            .map(|e| (e.action, e.target))
            .collect();
        entries.sort();
        entries
    }
}

fn json(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap_or_else(|e| panic!("{e}: {}", page.body))
}

fn code(page: &Page) -> String {
    json(page)["code"].as_str().unwrap().to_string()
}

/// The results of a batch that answered `200`.
fn outcomes(page: &Page) -> Vec<Value> {
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let results = json(page)["results"].as_array().unwrap().clone();
    for (i, result) in results.iter().enumerate() {
        assert_eq!(result["index"], i, "{result}");
    }
    results
}

fn statuses(results: &[Value]) -> Vec<u64> {
    results.iter().map(|r| r["status"].as_u64().unwrap()).collect()
}

#[tokio::test]
async fn gates_answer_once_for_the_whole_batch() {
    let fx = fixture(true).await;
    let ops = json!({ "operations": [{ "op": "create", "title": "x" }] });
    let page = fx
        .call(Method::POST, "/issues/batch", None, Some(ops.clone()), None)
        .await;
    assert_eq!(page.status, StatusCode::UNAUTHORIZED, "{}", page.body);

    let read = fx.token("alice", &[ApiScope::TrackerRead]).await;
    let bob = fx.token("bob", &[ApiScope::TrackerWrite]).await;
    for bearer in [&read, &bob] {
        let page = fx.batch(bearer, ops["operations"].clone()).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
        assert_eq!(code(&page), "forbidden");
    }
    let eve = fx.token("eve", &[ApiScope::TrackerWrite]).await;
    let page = fx.batch(&eve, ops["operations"].clone()).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);

    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let none = fixture(false).await;
    let alice_there = none.token("alice", &[ApiScope::TrackerWrite]).await;
    let page = none.batch(&alice_there, ops["operations"].clone()).await;
    assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{}", page.body);
    assert_eq!(code(&page), "tracker_unavailable");

    let list = json(&fx.get("/issues?status=all", &alice).await);
    assert!(list["items"].as_array().unwrap().is_empty(), "{list}");
}

#[tokio::test]
async fn results_come_in_order_and_a_failure_stops_nothing() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let one = fx.file(&alice, "one").await;

    let page = fx
        .batch(
            &alice,
            json!([
                { "op": "create", "title": "two", "body": "from a batch" },
                { "op": "edit", "number": one, "title": "one, renamed", "labels": [] },
                { "op": "close", "number": 99 },
                { "op": "comment", "number": one, "body": "   " },
                { "op": "close", "number": one },
                { "op": "explode", "number": one },
                { "op": "create", "title": "" },
                { "op": "comment", "number": one, "body": "done" },
                { "op": "close", "number": 0 },
                "not an object",
            ]),
        )
        .await;
    let results = outcomes(&page);
    assert_eq!(statuses(&results), [201, 200, 404, 400, 200, 400, 400, 201, 404, 400]);

    let two = results[0]["body"]["number"].as_u64().unwrap();
    let location = format!("/_api/v1/repos/{}/issues/{two}", fx.repo);
    assert_eq!(results[0]["headers"]["location"], location.as_str());
    assert_eq!(results[0]["body"]["author"], "alice");
    assert_eq!(results[1]["body"]["title"], "one, renamed");
    assert!(results[1]["headers"]["etag"].as_str().unwrap().starts_with('"'));
    // An error has the body the same call answers on its own.
    for (i, code) in [
        (2, "not_found"),
        (3, "invalid_parameter"),
        (5, "invalid_parameter"),
        (6, "invalid_parameter"),
        (8, "not_found"),
        (9, "invalid_parameter"),
    ] {
        assert_eq!(results[i]["body"]["code"], code, "{}", results[i]);
        assert!(results[i]["body"]["message"].is_string(), "{}", results[i]);
    }
    assert_eq!(results[7]["body"]["body"], "done");

    let stored = json(&fx.get(&format!("/issues/{one}"), &alice).await);
    assert_eq!(stored["title"], "one, renamed");
    assert_eq!(stored["status"], "closed");
    let comments = json(&fx.get(&format!("/issues/{one}/comments"), &alice).await);
    assert_eq!(comments["items"], json!([results[7]["body"]]));
}

#[tokio::test]
async fn more_than_a_hundred_operations_run_none() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let ops: Vec<Value> = (0..101)
        .map(|i| json!({ "op": "create", "title": format!("t{i}") }))
        .collect();
    let page = fx.batch(&alice, Value::from(ops)).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert_eq!(code(&page), "invalid_parameter");
    let page = fx.batch(&alice, json!([])).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    let page = fx
        .call(
            Method::POST,
            "/issues/batch",
            Some(&alice),
            Some(json!({ "operations": [], "atomic": true })),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);

    let list = json(&fx.get("/issues?status=all", &alice).await);
    assert!(list["items"].as_array().unwrap().is_empty(), "{list}");
    assert!(fx.audited("alice").await.is_empty());

    let ops: Vec<Value> = (0..100).map(|_| json!({ "op": "close", "number": 1 })).collect();
    assert_eq!(outcomes(&fx.batch(&alice, Value::from(ops)).await).len(), 100);
}

#[tokio::test]
async fn a_stale_if_match_fails_its_own_edit_only() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let one = fx.file(&alice, "one").await;
    let read = fx.get(&format!("/issues/{one}"), &alice).await;
    let stale = read.headers[header::ETAG].to_str().unwrap().to_string();

    let page = fx
        .batch(
            &alice,
            json!([
                { "op": "edit", "number": one, "if_match": stale, "title": "first" },
                { "op": "edit", "number": one, "if_match": stale, "title": "lost" },
                { "op": "edit", "number": one, "if_match": "\"not-ours!\"", "title": "lost" },
                { "op": "comment", "number": one, "body": "still runs" },
            ]),
        )
        .await;
    let results = outcomes(&page);
    assert_eq!(statuses(&results), [200, 409, 412, 201]);
    assert_eq!(results[1]["body"]["code"], "edit_conflict");
    assert_eq!(results[2]["body"]["code"], "precondition_failed");
    let fresh = results[0]["headers"]["etag"].as_str().unwrap();
    assert_ne!(fresh, stale);

    let page = fx
        .batch(
            &alice,
            json!([{ "op": "edit", "number": one, "if_match": fresh, "title": "second" }]),
        )
        .await;
    assert_eq!(statuses(&outcomes(&page)), [200]);
    assert_eq!(
        json(&fx.get(&format!("/issues/{one}"), &alice).await)["title"],
        "second"
    );
}

#[tokio::test]
async fn every_operation_acts_and_is_audited_as_the_tokens_owner() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let dave = fx.token("dave", &[ApiScope::TrackerWrite]).await;
    let one = fx.file(&alice, "one").await;

    let page = fx
        .batch(
            &dave,
            json!([
                { "op": "create", "title": "x", "author": "alice" },
                { "op": "create", "title": "x", "actor": "alice" },
                { "op": "comment", "number": one, "body": "hi", "author": "alice" },
                { "op": "close", "number": one, "actor": "alice" },
                { "op": "edit", "number": one, "title": "y", "actor": "alice" },
                { "op": "create", "title": "by dave" },
                { "op": "close", "number": one },
                { "op": "comment", "number": one, "body": "closing" },
                { "op": "reopen", "number": one },
            ]),
        )
        .await;
    let results = outcomes(&page);
    assert_eq!(statuses(&results), [400, 400, 400, 400, 400, 201, 200, 201, 200]);
    let two = results[5]["body"]["number"].as_u64().unwrap();
    assert_eq!(results[5]["body"]["author"], "dave");
    assert_eq!(results[6]["body"]["closed_by"], "dave");
    assert_eq!(results[7]["body"]["author"], "dave");

    let target = |n: u64| format!("alice/proj#{n}");
    let mut expected = vec![
        ("issue.create".to_string(), target(two)),
        ("issue.close".to_string(), target(one)),
        ("issue.comment".to_string(), target(one)),
        ("issue.reopen".to_string(), target(one)),
    ];
    expected.sort();
    assert_eq!(fx.audited("dave").await, expected);
    assert_eq!(fx.audited("alice").await, [("issue.create".to_string(), target(one))]);
}

#[tokio::test]
async fn a_dry_run_checks_every_operation_and_writes_nothing() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let one = fx.file(&alice, "one").await;
    let ops = json!({ "operations": [
        { "op": "create", "title": "two" },
        { "op": "edit", "number": one, "title": "renamed" },
        { "op": "close", "number": one },
        { "op": "comment", "number": one, "body": "hi" },
        { "op": "close", "number": 99 },
    ] });
    let page = fx
        .call(
            Method::POST,
            "/issues/batch?dry_run=true",
            Some(&alice),
            Some(ops),
            None,
        )
        .await;
    let results = outcomes(&page);
    assert_eq!(statuses(&results), [200, 200, 200, 200, 404]);
    assert!(results[0]["body"]["number"].is_null());
    assert_eq!(results[2]["body"]["status"], "closed");

    let stored = json(&fx.get(&format!("/issues/{one}"), &alice).await);
    assert_eq!(stored["title"], "one");
    assert_eq!(stored["status"], "open");
    let list = json(&fx.get("/issues?status=all", &alice).await);
    assert_eq!(list["items"].as_array().unwrap().len(), 1, "{list}");
    let comments = json(&fx.get(&format!("/issues/{one}/comments"), &alice).await);
    assert!(comments["items"].as_array().unwrap().is_empty(), "{comments}");
    assert_eq!(fx.audited("alice").await.len(), 1);
}

/// A dry run answers what the same batch then does, and that includes what its own
/// operations change for the ones after them.
#[tokio::test]
async fn a_dry_run_counts_what_its_earlier_operations_would_do() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let one = fx.file(&alice, "one").await;
    let two = fx.file(&alice, "two").await;
    let read = fx.get(&format!("/issues/{one}"), &alice).await;
    let version = read.headers[header::ETAG].to_str().unwrap().to_string();
    let ops = json!({ "operations": [
        { "op": "edit", "number": one, "if_match": version, "title": "renamed" },
        { "op": "edit", "number": one, "if_match": version, "title": "lost" },
        { "op": "close", "number": one },
        { "op": "close", "number": one },
        { "op": "edit", "number": one, "body": "text" },
        { "op": "reopen", "number": two },
        { "op": "reopen", "number": one },
        { "op": "reopen", "number": one },
        { "op": "close", "number": two },
    ] });
    let run = async |path| outcomes(&fx.call(Method::POST, path, Some(&alice), Some(ops.clone()), None).await);

    let preview = run("/issues/batch?dry_run=true").await;
    let stored = json(&fx.get(&format!("/issues/{one}"), &alice).await);
    assert_eq!((&stored["title"], &stored["status"]), (&json!("one"), &json!("open")));
    let written = run("/issues/batch").await;

    assert_eq!(statuses(&written), [200, 409, 200, 400, 200, 400, 200, 400, 200]);
    assert_eq!(statuses(&preview), statuses(&written));
    for (preview, written) in preview.iter().zip(&written) {
        for field in ["code", "title", "body", "status", "state", "closed_by", "close_reason"] {
            assert_eq!(preview["body"][field], written["body"][field], "{field}: {preview}");
        }
    }
}

#[tokio::test]
async fn an_idempotency_key_replays_the_whole_answer() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let ops = json!({ "operations": [{ "op": "create", "title": "once" }, { "op": "close", "number": 42 }] });
    let first = fx
        .call(
            Method::POST,
            "/issues/batch",
            Some(&alice),
            Some(ops.clone()),
            Some("k-1"),
        )
        .await;
    assert_eq!(statuses(&outcomes(&first)), [201, 404]);
    let again = fx
        .call(Method::POST, "/issues/batch", Some(&alice), Some(ops), Some("k-1"))
        .await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert_eq!(again.headers["idempotent-replayed"], "true");
    assert_eq!(json(&again), json(&first));
    let list = json(&fx.get("/issues?status=all", &alice).await);
    assert_eq!(list["items"].as_array().unwrap().len(), 1, "{list}");
}

/// The hierarchy a batch leaves is the one its later operations are held to, in
/// a dry run too.
#[tokio::test]
async fn a_dry_run_follows_the_parents_and_kinds_its_earlier_operations_set() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let one = fx.file(&alice, "one").await;
    let two = fx.file(&alice, "two").await;
    let three = fx.file(&alice, "three").await;
    let ops = json!({ "operations": [
        { "op": "edit", "number": one, "kind": "feature" },
        { "op": "edit", "number": two, "kind": "task", "parent": one },
        { "op": "edit", "number": one, "kind": "task" },
        { "op": "edit", "number": two, "kind": "epic" },
        { "op": "edit", "number": one, "parent": two },
        { "op": "edit", "number": three, "kind": "bug", "parent": two },
        { "op": "edit", "number": three, "kind": "subtask", "parent": two },
        { "op": "edit", "number": two, "parent": null },
        { "op": "edit", "number": one, "kind": "subtask" },
        { "op": "edit", "number": two, "kind": "subtask" },
    ] });
    let run = async |path| outcomes(&fx.call(Method::POST, path, Some(&alice), Some(ops.clone()), None).await);

    let preview = run("/issues/batch?dry_run=true").await;
    let written = run("/issues/batch").await;
    assert_eq!(statuses(&written), [200, 200, 400, 400, 400, 400, 200, 200, 200, 400]);
    for (preview, written) in preview.iter().zip(&written) {
        for field in ["code", "message", "kind", "parent"] {
            assert_eq!(preview["body"][field], written["body"][field], "{field}: {preview}");
        }
    }
}

/// An issue the batch files counts among its parent's children for the
/// operations after it, though a dry run has no number for it.
#[tokio::test]
async fn a_batch_files_issues_under_parents_as_its_dry_run_says() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let one = fx.file(&alice, "one").await;
    let ops = json!({ "operations": [
        { "op": "create", "title": "early", "kind": "epic", "parent": one },
        { "op": "edit", "number": one, "kind": "feature" },
        { "op": "edit", "number": one, "kind": "bug" },
        { "op": "create", "title": "same level", "kind": "feature", "parent": one },
        { "op": "create", "title": "nowhere", "kind": "task", "parent": 99 },
        { "op": "create", "title": "zero", "parent": 0 },
        { "op": "create", "title": "plain", "parent": one },
    ] });
    let run = async |path| outcomes(&fx.call(Method::POST, path, Some(&alice), Some(ops.clone()), None).await);

    let preview = run("/issues/batch?dry_run=true").await;
    let list = json(&fx.get("/issues?status=all", &alice).await);
    assert_eq!(list["items"].as_array().unwrap().len(), 1, "{list}");
    let written = run("/issues/batch").await;
    // The first child is an epic, which no kind given to its parent fits over.
    assert_eq!(statuses(&written), [201, 400, 400, 201, 400, 400, 201]);
    assert_eq!(statuses(&preview), [200, 400, 400, 200, 400, 400, 200]);
    for (preview, written) in preview.iter().zip(&written) {
        for field in ["code", "kind", "parent"] {
            assert_eq!(preview["body"][field], written["body"][field], "{field}: {preview}");
        }
    }
}
