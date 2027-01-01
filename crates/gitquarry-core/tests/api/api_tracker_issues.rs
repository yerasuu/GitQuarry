//! `/_api/v1/repos/{uid}/issues…` as a client sees it, through `api::router`
//! with a real `gitquarry-tracker` behind it, itself calling back into
//! core's real tracker API: the gates, the issue and comment writes, the
//! version a `PATCH` holds to, and who the tracker and the audit log record.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::{AppContext, TrackerLink};
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::config::ApiSection;
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, account, send, serve_core_tracker_api, spawn_tracker};
use gitquarry_wire::tracker::{IssueFlagDto, IssueFlagRequest, VIEWER_PARAM, Viewer};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `alice`'s private `alice/proj`, where `dave` is a developer, `bob` a
/// reporter and `eve` nothing.
struct Fixture {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    repo: Uid,
}

async fn fixture(tracker: bool) -> Fixture {
    let (dir, base) = base();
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
    seeded(dir, ctx).await
}

fn base() -> (tempfile::TempDir, AppContext) {
    let dir = tempfile::tempdir().unwrap();
    let section = ApiSection {
        requests_per_minute: 1200,
        ..ApiSection::default()
    };
    let base = AppContext {
        api_limits: ApiLimits::new(&section),
        ..gitquarry_test_support::ctx(dir.path())
    };
    (dir, base)
}

async fn seeded(dir: tempfile::TempDir, ctx: Arc<AppContext>) -> Fixture {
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
            ..ApiGrant::default()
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

fn etag(page: &Page) -> String {
    page.headers[header::ETAG].to_str().unwrap().to_string()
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
async fn gates_answer_in_order() {
    let fx = fixture(true).await;
    let page = fx.call(Method::GET, "/issues", None, None, None).await;
    assert_eq!(page.status, StatusCode::UNAUTHORIZED);
    assert_eq!(code(&page), "unauthenticated");

    let repo_only = fx.token("alice", &[ApiScope::RepoAdmin]).await;
    let page = fx.get("/issues", &repo_only).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);

    // A read token can't write, and a reporter's write token is capped by
    // its owner.
    let read = fx.token("alice", &[ApiScope::TrackerRead]).await;
    let page = fx.post("/issues", &read, json!({ "title": "x" })).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    let bob = fx.token("bob", &[ApiScope::TrackerWrite]).await;
    let page = fx.post("/issues", &bob, json!({ "title": "x" })).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(fx.get("/issues", &bob).await.status, StatusCode::OK);

    let eve = fx.token("eve", &[ApiScope::TrackerWrite]).await;
    let page = fx.get("/issues", &eve).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);

    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    for path in ["/issues/7", "/issues/007", "/issues/0", "/issues/x"] {
        let page = fx.get(path, &alice).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{path}: {}", page.body);
        assert_eq!(code(&page), "not_found");
    }
    let number = fx.file(&alice, "one", "").await;
    for id in ["nope", "..%2F..%2Fissues", "00000000000000000000000000000001-0123ABCD"] {
        let path = format!("/issues/{number}/comments/{id}");
        let page = fx.patch(&path, &alice, json!({ "body": "x" }), None).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{id}: {}", page.body);
    }
}

#[tokio::test]
async fn without_a_tracker_a_readable_repo_is_unavailable_and_an_unreadable_one_not_found() {
    let fx = fixture(false).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    for page in [
        fx.get("/issues", &alice).await,
        fx.get("/issues/1", &alice).await,
        fx.post("/issues", &alice, json!({ "title": "x" })).await,
    ] {
        assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{}", page.body);
        assert_eq!(code(&page), "tracker_unavailable");
    }
    let eve = fx.token("eve", &[ApiScope::TrackerWrite]).await;
    let page = fx.get("/issues", &eve).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
}

#[tokio::test]
async fn an_issue_is_filed_as_the_tokens_owner_read_back_and_listed_with_q() {
    let fx = fixture(true).await;
    let dave = fx.token("dave", &[ApiScope::TrackerWrite]).await;

    // Nothing in the body names the author.
    let page = fx
        .post("/issues", &dave, json!({ "title": "x", "author": "alice" }))
        .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    let page = fx
        .post("/issues", &dave, json!({ "title": "x", "actor": "alice" }))
        .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);

    let page = fx
        .post(
            "/issues",
            &dave,
            json!({ "title": "  Login breaks  ", "body": "on Safari" }),
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let issue = json(&page);
    let number = issue["number"].as_u64().unwrap();
    assert_eq!(issue["author"], "dave");
    assert_eq!(issue["title"], "Login breaks");
    assert_eq!(issue["status"], "open");
    assert_eq!(issue["uid"], number);
    let location = format!("/_api/v1/repos/{}/issues/{number}", fx.repo);
    assert_eq!(page.headers[header::LOCATION], location.as_str());
    assert_eq!(issue["url"], format!("http://gq.example{location}"));

    let trail = audit::list_recent(&fx.ctx.backend, &fx.ctx.cipher).await.unwrap();
    assert!(
        trail
            .iter()
            .any(|e| e.actor == "dave" && e.action == "issue.create" && e.target == format!("alice/proj#{number}")),
        "{trail:?}"
    );

    let page = fx.get(&format!("/issues/{number}"), &dave).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(etag(&page).starts_with('"'));
    assert_eq!(json(&page)["body"], "on Safari");

    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let other = fx.file(&alice, "Docs typo", "").await;
    fx.patch(
        &format!("/issues/{other}"),
        &alice,
        json!({ "assignees": ["alice"] }),
        None,
    )
    .await;

    let mine = fx.get("/issues?q=assignee%3Ame", &alice).await;
    assert_eq!(mine.status, StatusCode::OK, "{}", mine.body);
    assert_eq!(numbers(&mine), [other]);
    assert_eq!(numbers(&fx.get("/issues?q=author%3Ame", &dave).await), [number]);
    assert_eq!(numbers(&fx.get("/issues?q=safari", &dave).await), [number]);
    assert_eq!(numbers(&fx.get("/issues", &dave).await), [other, number]);
    assert_eq!(
        numbers(&fx.get("/issues?q=sort%3Acreated-asc", &dave).await),
        [number, other]
    );

    let page = fx.get("/issues?q=label%3A%22unterminated", &dave).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert_eq!(code(&page), "invalid_parameter");
    let long = "a".repeat(513);
    let page = fx.get(&format!("/issues?q={long}"), &dave).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    let page = fx.get("/issues?status=later", &dave).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
}

#[tokio::test]
async fn a_patch_holds_to_the_version_it_names() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let number = fx.file(&alice, "first", "body").await;
    let path = format!("/issues/{number}");
    let read = etag(&fx.get(&path, &alice).await);

    let page = fx.patch(&path, &alice, json!({ "title": "second" }), Some(&read)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let edited = json(&page);
    assert_eq!(edited["title"], "second");
    assert_eq!(edited["body"], "body", "a field not sent stays as stored");
    let fresh = etag(&page);
    assert_ne!(fresh, read);

    // The tag read before that edit no longer names the stored version.
    let page = fx.patch(&path, &alice, json!({ "title": "third" }), Some(&read)).await;
    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
    assert_eq!(code(&page), "edit_conflict");
    assert_eq!(json(&fx.get(&path, &alice).await)["title"], "second");

    let page = fx
        .patch(&path, &alice, json!({ "title": "x" }), Some("\"not-ours!\""))
        .await;
    assert_eq!(page.status, StatusCode::PRECONDITION_FAILED, "{}", page.body);

    // Without `If-Match` it holds to the version it read itself.
    let page = fx
        .patch(&path, &alice, json!({ "milestone": null, "labels": [] }), None)
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    let page = fx.patch(&path, &alice, json!({ "title": "" }), None).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    let page = fx.patch(&path, &alice, json!({ "actor": "bob" }), None).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
}

#[tokio::test]
async fn close_and_reopen_record_the_tokens_owner() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let dave = fx.token("dave", &[ApiScope::TrackerWrite]).await;
    let number = fx.file(&alice, "bug", "").await;

    let dry = fx
        .call(
            Method::POST,
            &format!("/issues/{number}/close?dry_run=true"),
            Some(&dave),
            None,
            None,
        )
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    assert_eq!(json(&dry)["status"], "closed");
    assert_eq!(json(&dry)["close_reason"], json!({ "type": "manual" }));
    assert_eq!(
        json(&fx.get(&format!("/issues/{number}"), &dave).await)["status"],
        "open"
    );

    let page = fx.post(&format!("/issues/{number}/close"), &dave, json!({})).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let closed = json(&page);
    assert_eq!(closed["status"], "closed");
    assert_eq!(closed["closed_by"], "dave");
    assert_eq!(closed["close_reason"]["type"], "manual");
    assert_eq!(numbers(&fx.get("/issues?q=is%3Aclosed", &dave).await), [number]);
    assert!(numbers(&fx.get("/issues", &dave).await).is_empty());
    assert_eq!(numbers(&fx.get("/issues?status=all", &dave).await), [number]);

    let reopen = format!("/issues/{number}/reopen");
    let dry = json(&fx.post(&format!("{reopen}?dry_run=true"), &dave, json!({})).await);
    assert_eq!(dry["status"], "open", "{dry}");
    assert!(dry["close_reason"].is_null() && dry["closed_by"].is_null(), "{dry}");

    let page = fx.post(&reopen, &dave, json!({})).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["status"], "open");

    let actions: Vec<(String, String)> = audit::list_recent(&fx.ctx.backend, &fx.ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.actor == "dave")
        .map(|e| (e.action, e.target))
        .collect();
    let target = format!("alice/proj#{number}");
    for action in ["issue.close", "issue.reopen"] {
        assert!(
            actions.contains(&(action.to_string(), target.clone())),
            "{action}: {actions:?}"
        );
    }
}

#[tokio::test]
async fn a_dry_run_of_close_or_reopen_answers_as_the_write_does() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let resolved = fx.ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    let states = "todo | To do\nshipped | Shipped | terminal\nwontfix | Won't fix | terminal";
    let _ = gitquarry_core::domain::workflow::set_states(&fx.ctx, &resolved, states, &BTreeSet::new(), Locale::En)
        .await
        .unwrap();
    let number = fx.file(&alice, "bug", "").await;

    for (action, state) in [("close", "shipped"), ("reopen", "todo")] {
        let path = format!("/issues/{number}/{action}");
        let dry = fx.post(&format!("{path}?dry_run=true"), &alice, json!({})).await;
        assert_eq!(dry.status, StatusCode::OK, "{action}: {}", dry.body);
        assert_eq!(json(&dry)["state"], state, "{action}");
        let done = fx.post(&path, &alice, json!({})).await;
        assert_eq!(done.status, StatusCode::OK, "{action}: {}", done.body);
        assert_eq!(json(&done)["state"], state, "{action}");

        let dry = fx.post(&format!("{path}?dry_run=true"), &alice, json!({})).await;
        let refused = fx.post(&path, &alice, json!({})).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{action}: {}", refused.body);
        assert_eq!(dry.status, refused.status, "{action}: {}", dry.body);
        assert_eq!(json(&dry)["error"], json(&refused)["error"], "{action}");
    }
}

/// A dry run of filing or editing an issue is refused for a label, assignee, milestone,
/// priority or kind that the repo doesn't have as the write is, and passes what it takes.
#[tokio::test]
async fn a_dry_run_checks_the_names_an_issue_is_given_as_the_write_does() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let resolved = fx.ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    let _ = gitquarry_core::domain::repo::set_labels(&fx.ctx, &resolved, "bug:#ff0000")
        .await
        .unwrap();
    let link = fx.ctx.tracker.as_ref().unwrap();
    for title in ["open", "closed"] {
        gitquarry_core::tracker_client::create_milestone(link, &fx.repo, &Viewer::public(), title, "", "", "")
            .await
            .unwrap();
    }
    gitquarry_core::tracker_client::close_milestone(link, &fx.repo, &Viewer::public(), 2)
        .await
        .unwrap();
    let number = fx.file(&alice, "one", "").await;

    for input in [
        json!({ "title": "two", "priority": "p9" }),
        json!({ "title": "two", "kind": "nope" }),
    ] {
        let dry = fx.post("/issues?dry_run=true", &alice, input.clone()).await;
        let refused = fx.post("/issues", &alice, input.clone()).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{input}: {}", refused.body);
        assert_eq!(dry.status, refused.status, "{input}: {}", dry.body);
        assert_eq!(json(&dry)["error"], json(&refused)["error"], "{input}");
    }

    let many = |count: usize| (0..count).map(|i| format!("n{i}")).collect::<Vec<_>>();
    let path = format!("/issues/{number}");
    let dry_path = format!("{path}?dry_run=true");
    for (input, status) in [
        (json!({ "labels": ["bug", "nope"] }), StatusCode::BAD_REQUEST),
        (json!({ "labels": many(33) }), StatusCode::BAD_REQUEST),
        (json!({ "assignees": ["nobody"] }), StatusCode::BAD_REQUEST),
        (json!({ "assignees": ["eve"] }), StatusCode::BAD_REQUEST),
        (json!({ "assignees": many(17) }), StatusCode::BAD_REQUEST),
        (json!({ "milestone": 9 }), StatusCode::BAD_REQUEST),
        (json!({ "milestone": 2 }), StatusCode::BAD_REQUEST),
        (json!({ "priority": "p9" }), StatusCode::BAD_REQUEST),
        (json!({ "kind": "nope" }), StatusCode::BAD_REQUEST),
        (
            json!({ "labels": [" bug"], "assignees": ["bob"], "milestone": 1 }),
            StatusCode::OK,
        ),
    ] {
        let dry = fx.patch(&dry_path, &alice, input.clone(), None).await;
        let written = fx.patch(&path, &alice, input.clone(), None).await;
        assert_eq!(written.status, status, "{input}: {}", written.body);
        assert_eq!(dry.status, written.status, "{input}: {}", dry.body);
        let (dry, written) = (json(&dry), json(&written));
        for field in ["error", "labels", "assignees", "milestone"] {
            assert_eq!(dry[field], written[field], "{input}: {field}");
        }
    }
}

/// Filing took only title, body, priority, kind and parent (#1432).
#[tokio::test]
async fn an_issue_is_filed_with_all_its_fields_or_not_at_all() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let resolved = fx.ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    let _ = gitquarry_core::domain::repo::set_labels(&fx.ctx, &resolved, "bug:#ff0000")
        .await
        .unwrap();
    let link = fx.ctx.tracker.as_ref().unwrap();
    for title in ["open", "closed"] {
        gitquarry_core::tracker_client::create_milestone(link, &fx.repo, &Viewer::public(), title, "", "", "")
            .await
            .unwrap();
    }
    gitquarry_core::tracker_client::close_milestone(link, &fx.repo, &Viewer::public(), 2)
        .await
        .unwrap();

    let many = |count: usize| (0..count).map(|i| format!("n{i}")).collect::<Vec<_>>();
    for input in [
        json!({ "title": "x", "labels": ["bug", "nope"] }),
        json!({ "title": "x", "labels": many(33) }),
        json!({ "title": "x", "assignees": ["eve"] }),
        json!({ "title": "x", "assignees": many(17) }),
        json!({ "title": "x", "milestone": 9 }),
        json!({ "title": "x", "milestone": 2 }),
        json!({ "title": "x", "estimate": 1001 }),
    ] {
        let dry = fx.post("/issues?dry_run=true", &alice, input.clone()).await;
        let refused = fx.post("/issues", &alice, input.clone()).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{input}: {}", refused.body);
        assert_eq!(dry.status, refused.status, "{input}: {}", dry.body);
    }
    assert!(numbers(&fx.get("/issues", &alice).await).is_empty());

    let input = json!({
        "title": "x", "labels": [" bug", "bug"], "assignees": ["bob", "bob"], "milestone": 1, "estimate": 5,
    });
    let dry = fx.post("/issues?dry_run=true", &alice, input.clone()).await;
    let written = fx.post("/issues", &alice, input).await;
    assert_eq!(written.status, StatusCode::CREATED, "{}", written.body);
    let (dry, written) = (json(&dry), json(&written));
    for field in ["labels", "assignees", "milestone", "estimate"] {
        assert_eq!(dry[field], written[field], "{field}: {dry}");
    }
    assert_eq!(written["labels"], json!(["bug"]));
    assert_eq!(written["assignees"], json!(["bob"]));
    assert_eq!((&written["milestone"], &written["estimate"]), (&json!(1), &json!(5)));
}

/// The levels of the default kinds hold for an edit through the API as for one
/// in the web, and a dry run foresees the refusal, word for word.
#[tokio::test]
async fn a_kind_that_does_not_fit_the_hierarchy_is_refused_by_the_write_and_its_dry_run() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let mut numbers = Vec::new();
    for kind in ["feature", "task", "subtask"] {
        let page = fx.post("/issues", &alice, json!({ "title": kind, "kind": kind })).await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        numbers.push(json(&page)["number"].as_u64().unwrap());
    }
    let link = fx.ctx.tracker.as_ref().unwrap();
    for pair in numbers.windows(2) {
        let edit = gitquarry_wire::tracker::EditIssueRelationsRequest {
            actor: "alice".to_string(),
            parent: Some(pair[0]),
            blocks: Vec::new(),
            blocked_by: Vec::new(),
            estimate: None,
            is_moderator: true,
        };
        let written =
            gitquarry_core::tracker_client::edit_issue_relations(link, &fx.repo, &Viewer::public(), pair[1], &edit)
                .await
                .unwrap();
        assert!(written);
    }

    let path = format!("/issues/{}", numbers[1]);
    for (kind, status) in [
        ("epic", StatusCode::BAD_REQUEST),
        ("feature", StatusCode::BAD_REQUEST),
        ("subtask", StatusCode::BAD_REQUEST),
        ("bug", StatusCode::OK),
    ] {
        let input = json!({ "kind": kind });
        let dry = fx
            .patch(&format!("{path}?dry_run=true"), &alice, input.clone(), None)
            .await;
        let written = fx.patch(&path, &alice, input, None).await;
        assert_eq!(written.status, status, "{kind}: {}", written.body);
        assert_eq!(dry.status, status, "{kind}: {}", dry.body);
        assert_eq!(json(&dry)["error"], json(&written)["error"], "{kind}");
    }
}

/// Files one issue per kind, `None` for one without, and answers their numbers.
async fn of_kinds(fx: &Fixture, bearer: &str, kinds: &[Option<&str>]) -> Vec<u64> {
    let mut numbers = Vec::with_capacity(kinds.len());
    for kind in kinds {
        let page = fx
            .post("/issues", bearer, json!({ "title": "one", "kind": kind }))
            .await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        numbers.push(json(&page)["number"].as_u64().unwrap());
    }
    numbers
}

#[tokio::test]
async fn a_parent_is_set_moved_and_cleared_as_its_dry_run_says() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let kinds = [Some("epic"), Some("feature"), Some("task"), Some("task"), None];
    let numbers = of_kinds(&fx, &alice, &kinds).await;
    let [epic, feature, task, other, plain] = numbers[..] else {
        panic!("{numbers:?}")
    };

    let (ok, bad) = (StatusCode::OK, StatusCode::BAD_REQUEST);
    for (number, input, status) in [
        (feature, json!({ "parent": epic }), ok),
        (task, json!({ "parent": feature }), ok),
        (task, json!({ "parent": other }), bad),
        (task, json!({ "parent": task }), bad),
        (task, json!({ "parent": 99 }), bad),
        (task, json!({ "parent": 0 }), bad),
        (task, json!({ "parent": "1" }), bad),
        (epic, json!({ "parent": task }), bad),
        (epic, json!({ "parent": task, "kind": null }), bad),
        (task, json!({ "title": "keeps its parent" }), ok),
        (task, json!({ "parent": other, "kind": "subtask" }), ok),
        (other, json!({ "kind": "subtask" }), bad),
        (task, json!({ "kind": "epic" }), bad),
        (task, json!({ "kind": "epic", "parent": null }), ok),
        (plain, json!({ "parent": other }), ok),
        (other, json!({ "parent": plain }), bad),
        (plain, json!({ "parent": null }), ok),
    ] {
        let path = format!("/issues/{number}");
        let before = json(&fx.get(&path, &alice).await)["parent"].clone();
        let dry = fx
            .patch(&format!("{path}?dry_run=true"), &alice, input.clone(), None)
            .await;
        assert_eq!(json(&fx.get(&path, &alice).await)["parent"], before, "{input}");
        let written = fx.patch(&path, &alice, input.clone(), None).await;
        assert_eq!(written.status, status, "#{number} {input}: {}", written.body);
        assert_eq!(dry.status, status, "#{number} {input}: {}", dry.body);
        let (dry, written) = (json(&dry), json(&written));
        for field in ["code", "message", "parent", "kind"] {
            assert_eq!(dry[field], written[field], "#{number} {input}: {field}");
        }
        if status == ok {
            let expected = input.get("parent").unwrap_or(&before);
            assert_eq!(&written["parent"], expected, "#{number} {input}");
        }
    }
    let timeline = json(&fx.get(&format!("/issues/{plain}/timeline"), &alice).await);
    let moves: Vec<&Value> = timeline["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["type"] == "parent_changed")
        .collect();
    assert_eq!(moves.len(), 2, "{timeline}");
    assert_eq!(moves[0]["actor"], "alice");
}

#[tokio::test]
async fn an_issue_is_filed_under_a_parent_as_its_dry_run_says() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let numbers = of_kinds(&fx, &alice, &[Some("epic"), Some("task"), None]).await;
    let [epic, task, plain] = numbers[..] else {
        panic!("{numbers:?}")
    };

    let (ok, bad) = (StatusCode::CREATED, StatusCode::BAD_REQUEST);
    let mut filed = numbers.len();
    for (input, status) in [
        (json!({ "title": "x", "kind": "feature", "parent": epic }), ok),
        (json!({ "title": "x", "parent": task }), ok),
        (json!({ "title": "x", "kind": "epic", "parent": plain }), ok),
        (json!({ "title": "x", "kind": "task", "parent": null }), ok),
        (json!({ "title": "x", "kind": "task", "parent": task }), bad),
        (json!({ "title": "x", "kind": "epic", "parent": task }), bad),
        (json!({ "title": "x", "kind": "nope", "parent": 99 }), bad),
        (json!({ "title": "x", "parent": 99 }), bad),
        (json!({ "title": "x", "parent": 0 }), bad),
        (json!({ "title": "x", "parent": "1" }), bad),
    ] {
        let dry = fx.post("/issues?dry_run=true", &alice, input.clone()).await;
        let written = fx.post("/issues", &alice, input.clone()).await;
        assert_eq!(written.status, status, "{input}: {}", written.body);
        assert_eq!(dry.status.is_success(), status == ok, "{input}: {}", dry.body);
        let (dry, written) = (json(&dry), json(&written));
        for field in ["code", "message", "parent", "kind"] {
            assert_eq!(dry[field], written[field], "{input}: {field}");
        }
        if status == ok {
            filed += 1;
            let stored = json(&fx.get(&format!("/issues/{}", written["number"]), &alice).await);
            assert_eq!(stored["parent"], input["parent"], "{input}");
            assert_eq!(stored["kind"], input["kind"], "{input}");
        }
        let listed = numbers_of_all(&fx, &alice).await;
        assert_eq!(listed.len(), filed, "{input}");
    }
}

async fn numbers_of_all(fx: &Fixture, bearer: &str) -> Vec<u64> {
    numbers(&fx.get("/issues?status=all&limit=100", bearer).await)
}

#[tokio::test]
async fn an_issue_is_not_filed_below_the_deepest_parent_allowed() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let mut parent = fx.file(&alice, "top", "").await;
    for _ in 0..gitquarry_wire::tracker::MAX_ISSUE_PARENT_DEPTH {
        let page = fx
            .post("/issues", &alice, json!({ "title": "below", "parent": parent }))
            .await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        parent = json(&page)["number"].as_u64().unwrap();
    }
    let input = json!({ "title": "too deep", "parent": parent });
    let dry = fx.post("/issues?dry_run=true", &alice, input.clone()).await;
    let refused = fx.post("/issues", &alice, input).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert_eq!(dry.status, refused.status, "{}", dry.body);
    assert_eq!(json(&dry)["message"], json(&refused)["message"]);
}

#[tokio::test]
async fn filing_under_a_parent_needs_write() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let parent = fx.file(&alice, "top", "").await;
    let input = json!({ "title": "below", "parent": parent });

    let reader = fx.token("alice", &[ApiScope::TrackerRead]).await;
    let reporter = fx.token("bob", &[ApiScope::TrackerWrite]).await;
    for bearer in [&reader, &reporter] {
        for path in ["/issues", "/issues?dry_run=true"] {
            let page = fx.post(path, bearer, input.clone()).await;
            assert_eq!(page.status, StatusCode::FORBIDDEN, "{path}: {}", page.body);
        }
    }
    let stranger = fx.token("eve", &[ApiScope::TrackerWrite]).await;
    let page = fx.post("/issues", &stranger, input.clone()).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
    assert_eq!(numbers_of_all(&fx, &alice).await, [parent]);

    let developer = fx.token("dave", &[ApiScope::TrackerWrite]).await;
    let page = fx.post("/issues", &developer, input).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(json(&page)["parent"], parent);
}

#[tokio::test]
async fn setting_a_parent_needs_write_and_holds_to_the_version_named() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let numbers = of_kinds(&fx, &alice, &[None, None]).await;
    let path = format!("/issues/{}", numbers[1]);
    let input = json!({ "parent": numbers[0] });

    let reader = fx.token("alice", &[ApiScope::TrackerRead]).await;
    let reporter = fx.token("bob", &[ApiScope::TrackerWrite]).await;
    for bearer in [&reader, &reporter] {
        let page = fx.patch(&path, bearer, input.clone(), None).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    }
    let stale = etag(&fx.get(&path, &alice).await);
    let page = fx.patch(&path, &alice, json!({ "title": "moved on" }), None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = fx.patch(&path, &alice, input, Some(&stale)).await;
    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
    assert_eq!(json(&fx.get(&path, &alice).await)["parent"], Value::Null);
}

#[tokio::test]
async fn the_kinds_are_listed_with_their_levels_to_who_reads_the_issues() {
    let fx = fixture(true).await;
    let bob = fx.token("bob", &[ApiScope::TrackerRead]).await;
    let page = fx.get("/issues/kinds", &bob).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let listed = json(&page);
    assert_eq!(listed["kinds"][0], json!({ "id": "epic", "name": "Epic", "level": 1 }));
    assert_eq!(listed["kinds"].as_array().unwrap().len(), 6);

    let resolved = fx.ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    let _ = gitquarry_core::domain::issue_fields::set_choices(
        &fx.ctx,
        &resolved,
        gitquarry_core::domain::issue_fields::IssueField::Kind,
        "story | Story | 2\nchore | Chore",
        &BTreeSet::new(),
        Locale::En,
    )
    .await
    .unwrap();
    let listed = json(&fx.get("/issues/kinds", &bob).await);
    assert_eq!(
        listed["kinds"],
        json!([
            { "id": "story", "name": "Story", "level": 2 },
            { "id": "chore", "name": "Chore", "level": null },
        ])
    );

    let code_only = fx.token("alice", &[ApiScope::RepoWrite]).await;
    let page = fx.get("/issues/kinds", &code_only).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    let stranger = fx.token("eve", &[ApiScope::TrackerRead]).await;
    let page = fx.get("/issues/kinds", &stranger).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
}

/// What an issue already holds is no reason to refuse editing the rest of it.
#[tokio::test]
async fn a_dry_run_keeps_what_the_repo_has_since_dropped_as_the_write_does() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let link = fx.ctx.tracker.as_ref().unwrap();
    gitquarry_core::tracker_client::create_milestone(link, &fx.repo, &Viewer::public(), "first", "", "", "")
        .await
        .unwrap();
    let number = fx.file(&alice, "one", "").await;
    let path = format!("/issues/{number}");
    let input = json!({ "assignees": ["bob"], "milestone": 1 });
    let set = fx.patch(&path, &alice, input, None).await;
    assert_eq!(set.status, StatusCode::OK, "{}", set.body);
    gitquarry_core::tracker_client::close_milestone(link, &fx.repo, &Viewer::public(), 1)
        .await
        .unwrap();
    let _ = gitquarry_core::domain::repo::set_permission(&fx.ctx, &fx.repo, "bob", None, Locale::En)
        .await
        .unwrap();

    for path in [format!("{path}?dry_run=true"), path] {
        let page = fx.patch(&path, &alice, json!({ "title": "renamed" }), None).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
    }
}

/// The indentation of the first line makes a Markdown code block.
#[tokio::test]
async fn a_comment_keeps_the_indentation_it_starts_with() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let number = fx.file(&alice, "bug", "").await;
    let comments = format!("/issues/{number}/comments");

    let page = fx
        .post(&comments, &alice, json!({ "body": "\n \n    let a;\n    let b;\n\n" }))
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(json(&page)["body"], "    let a;\n    let b;");
    let listed = json(&fx.get(&comments, &alice).await);
    let id = listed["items"][0]["id"].as_str().unwrap();

    let one = format!("{comments}/{id}");
    let page = fx.patch(&one, &alice, json!({ "body": "\tcode\n" }), None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["body"], "\tcode");
}

/// It used to answer `null` for both, so editing a new comment took a listing.
#[tokio::test]
async fn a_new_comment_answers_what_editing_it_takes() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let number = fx.file(&alice, "bug", "").await;
    let comments = format!("/issues/{number}/comments");

    let dry = fx
        .post(&format!("{comments}?dry_run=true"), &alice, json!({ "body": "hi" }))
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    assert!(
        json(&dry)["id"].is_null() && json(&dry)["etag"].is_null(),
        "{}",
        dry.body
    );

    let page = fx.post(&comments, &alice, json!({ "body": "hi" })).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let added = json(&page);
    let listed = json(&fx.get(&comments, &alice).await);
    assert_eq!(listed["items"], json!([added]));
    let tag = added["etag"].as_str().unwrap();
    assert_eq!(page.headers[header::ETAG], tag);

    let one = format!("{comments}/{}", added["id"].as_str().unwrap());
    let page = fx.patch(&one, &alice, json!({ "body": "edited" }), Some(tag)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = fx.patch(&one, &alice, json!({ "body": "again" }), Some(tag)).await;
    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
}

#[tokio::test]
async fn comments_are_added_edited_by_their_author_only_and_deleted() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let dave = fx.token("dave", &[ApiScope::TrackerWrite]).await;
    let number = fx.file(&alice, "bug", "").await;
    let comments = format!("/issues/{number}/comments");

    let page = fx.post(&comments, &alice, json!({ "body": "  " })).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    let page = fx
        .post(&comments, &alice, json!({ "body": "by alice", "author": "dave" }))
        .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    let page = fx.post(&comments, &alice, json!({ "body": "by alice" })).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(json(&page)["author"], "alice");
    let page = fx.post("/issues/99/comments", &alice, json!({ "body": "x" })).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);

    let page = fx.get(&comments, &dave).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let listed = json(&page);
    let comment = &listed["items"][0];
    assert_eq!(comment["author"], "alice");
    let id = comment["id"].as_str().unwrap().to_string();
    let tag = comment["etag"].as_str().unwrap().to_string();
    let one = format!("{comments}/{id}");

    // The tracker refuses someone else's edit, a developer's included.
    let page = fx.patch(&one, &dave, json!({ "body": "by dave" }), None).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(code(&page), "forbidden");

    let page = fx.patch(&one, &alice, json!({ "body": "edited" }), Some(&tag)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["body"], "edited");
    let page = fx.patch(&one, &alice, json!({ "body": "again" }), Some(&tag)).await;
    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
    assert_eq!(code(&page), "edit_conflict");

    // A developer may delete it, as a moderator.
    let page = fx.call(Method::DELETE, &one, Some(&dave), None, None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["body"], "edited");
    assert!(
        json(&fx.get(&comments, &dave).await)["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let actions: Vec<(String, String)> = audit::list_recent(&fx.ctx.backend, &fx.ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .map(|e| (e.actor, e.action))
        .collect();
    for (actor, action) in [
        ("alice", "issue.comment"),
        ("alice", "issue.comment.edit"),
        ("dave", "issue.comment.delete"),
    ] {
        assert!(
            actions.contains(&(actor.to_string(), action.to_string())),
            "{action}: {actions:?}"
        );
    }
}

#[tokio::test]
async fn pages_are_capped_and_resume_from_the_cursor() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let mut filed = Vec::new();
    for title in ["a", "b", "c"] {
        filed.push(fx.file(&alice, title, "").await);
    }
    filed.reverse();

    let page = fx.get("/issues?limit=1000", &alice).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert_eq!(code(&page), "invalid_parameter");

    let first = fx.get("/issues?limit=2", &alice).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert_eq!(numbers(&first), filed[..2]);
    let cursor = json(&first)["next_cursor"].as_str().unwrap().to_string();
    let second = fx.get(&format!("/issues?limit=2&cursor={cursor}"), &alice).await;
    assert_eq!(numbers(&second), filed[2..]);
    assert!(json(&second)["next_cursor"].is_null());

    // A cursor is bound to its query.
    let page = fx
        .get(&format!("/issues?limit=2&status=all&cursor={cursor}"), &alice)
        .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert_eq!(code(&page), "invalid_cursor");
}

/// Forwards to the tracker at `base_url` and adds up the bytes of its answers.
async fn measured(base_url: String) -> (String, Arc<AtomicUsize>) {
    let bytes = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&bytes);
    let forward = move |request: Request<Body>| {
        let (base_url, counted) = (base_url.clone(), Arc::clone(&counted));
        async move {
            let answer = reqwest::Client::new()
                .get(format!("{base_url}{}", request.uri()))
                .headers(request.headers().clone())
                .send()
                .await
                .unwrap();
            let status = answer.status();
            let body = answer.bytes().await.unwrap();
            counted.fetch_add(body.len(), Ordering::SeqCst);
            (status, body)
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(forward);
    tokio::spawn(async move { axum::serve(listener, app).await });
    (format!("http://{addr}"), bytes)
}

/// A page of one issue used to fetch every issue of the repo with its body
/// (#794).
#[tokio::test]
async fn a_page_fetches_only_its_own_issues_from_the_tracker() {
    const BODY: usize = 20_000;
    let mut fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let mut filed = Vec::new();
    for n in 0..5 {
        filed.push(fx.file(&alice, &format!("bug {n}"), &"x".repeat(BODY)).await);
    }
    let link = fx.ctx.tracker.as_ref().unwrap();
    let (base_url, bytes) = measured(link.base_url.clone()).await;
    let tracker = TrackerLink {
        base_url,
        internal_token: link.internal_token.clone(),
        http: link.http.clone(),
    };
    let base = gitquarry_test_support::ctx(fx._dir.path());
    fx.ctx = Arc::new(AppContext {
        tracker: Some(tracker),
        backend: Arc::clone(&fx.ctx.backend),
        cipher: Arc::clone(&fx.ctx.cipher),
        ..base
    });

    // Limits that change between pages: a page starts where the last one ended.
    let mut seen = Vec::new();
    let mut cursor = String::new();
    for limit in [1, 2, 1, 1] {
        let before = bytes.load(Ordering::SeqCst);
        let query = format!("/issues?q=bug%20sort:created-asc&limit={limit}&cursor={cursor}");
        let page = fx.get(&query, &alice).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let sent = bytes.load(Ordering::SeqCst) - before;
        assert!(sent < (limit + 1) * BODY, "{sent} bytes for a page of {limit}");
        assert!(sent > limit * BODY, "{sent} bytes: not through the measured link");
        seen.extend(numbers(&page));
        cursor = json(&page)["next_cursor"].as_str().unwrap_or_default().to_string();
    }
    assert_eq!(seen, filed);
    assert_eq!(cursor, "", "a page after the last one");
}

#[tokio::test]
async fn the_issue_schema_holds_the_fields_an_answer_sends() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let number = fx.file(&alice, "bug", "").await;
    fx.post(&format!("/issues/{number}/comments"), &alice, json!({ "body": "hi" }))
        .await;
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
    let fields = |schema: &Value| -> Vec<String> {
        let mut names: Vec<String> = match schema.get("allOf") {
            Some(parts) => parts
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|part| {
                    let part = match part["$ref"].as_str() {
                        Some(r) => &schemas[r.rsplit('/').next().unwrap()],
                        None => part,
                    };
                    part["properties"]
                        .as_object()
                        .unwrap()
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .collect(),
            None => schema["properties"].as_object().unwrap().keys().cloned().collect(),
        };
        names.sort();
        names
    };
    let sent = |answer: &Value| -> Vec<String> {
        let mut names: Vec<String> = answer.as_object().unwrap().keys().cloned().collect();
        names.sort();
        names
    };
    let issue = json(&fx.get(&format!("/issues/{number}"), &alice).await);
    assert_eq!(fields(&schemas["Issue"]), sent(&issue));
    let comments = json(&fx.get(&format!("/issues/{number}/comments"), &alice).await);
    assert_eq!(fields(&schemas["IssueComment"]), sent(&comments["items"][0]));
}

#[tokio::test]
async fn locked_and_pinned_are_read_but_never_written_here() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let number = fx.file(&alice, "bug", "").await;
    let path = format!("/issues/{number}");
    let fresh = json(&fx.get(&path, &alice).await);
    assert_eq!(fresh["locked"], false);
    assert_eq!(fresh["pinned"], false);

    let link = fx.ctx.tracker.as_ref().unwrap();
    for flag in [IssueFlagDto::Locked, IssueFlagDto::Pinned] {
        let req = IssueFlagRequest {
            actor: "alice".to_string(),
            is_moderator: true,
            flag,
            enabled: true,
            expected_version: None,
        };
        assert!(
            gitquarry_core::tracker_client::set_issue_flag(link, &fx.repo, &Viewer::public(), number, &req)
                .await
                .unwrap()
        );
    }
    let flagged = json(&fx.get(&path, &alice).await);
    assert_eq!(flagged["locked"], true);
    assert_eq!(flagged["pinned"], true);
    let listed = json(&fx.get("/issues", &alice).await);
    assert_eq!(listed["items"][0]["pinned"], true);

    for field in ["locked", "pinned"] {
        let page = fx.patch(&path, &alice, json!({ field: false }), None).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{field}: {}", page.body);
        assert_eq!(code(&page), "invalid_parameter");
    }
    let still = json(&fx.get(&path, &alice).await);
    assert_eq!(still["locked"], true);
    assert_eq!(still["pinned"], true);

    // A developer's token still comments on a locked issue: every API
    // write already needs developer.
    let page = fx
        .post(&format!("{path}/comments"), &alice, json!({ "body": "noted" }))
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
}

fn related_numbers(page: &Page) -> Vec<u64> {
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = json(page);
    let items = body["items"].as_array().unwrap();
    items.iter().map(|issue| issue["number"].as_u64().unwrap()).collect()
}

#[tokio::test]
async fn issues_are_related_and_unrelated_by_a_developer() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let bob = fx.token("bob", &[ApiScope::TrackerWrite]).await;
    let one = fx.file(&alice, "one", "").await;
    let two = fx.file(&alice, "two", "").await;
    let path = format!("/issues/{one}/related");

    let dry = fx
        .post(&format!("{path}?dry_run=true"), &alice, json!({ "add": [two] }))
        .await;
    assert_eq!(related_numbers(&dry), [two]);
    assert!(related_numbers(&fx.get(&path, &alice).await).is_empty());

    let refused = fx.post(&path, &bob, json!({ "add": [two] })).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    for bad in [
        json!({ "add": [one] }),
        json!({ "add": [99] }),
        json!({ "add": [two, two] }),
        json!({ "blocks": [two] }),
    ] {
        let refused = fx.post(&path, &alice, bad.clone()).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{bad}: {}", refused.body);
    }

    let added = fx.post(&path, &alice, json!({ "add": [two] })).await;
    assert_eq!(related_numbers(&added), [two]);
    let other = fx.get(&format!("/issues/{two}/related"), &bob).await;
    assert_eq!(related_numbers(&other), [one]);
    assert_eq!(json(&other)["items"][0]["title"], "one");
    assert_eq!(json(&other)["unreadable"], 0);

    let removed = fx.post(&path, &alice, json!({ "remove": [two] })).await;
    assert!(related_numbers(&removed).is_empty());
    let missing = fx.get("/issues/99/related", &alice).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "{}", missing.body);
}

/// A token without the permission to see what is confidential: not
/// even its owner's uid goes along: tracker would show it what it shows them.
#[tokio::test]
async fn a_token_asks_the_tracker_only_for_what_is_public() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    let stub = axum::Router::new().fallback(move |uri: axum::http::Uri| async move {
        record.lock().unwrap().push(uri);
        StatusCode::INTERNAL_SERVER_ERROR
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, stub).await });
    let (dir, base) = base();
    let link = TrackerLink {
        base_url: format!("http://{addr}"),
        internal_token: "unused".to_string(),
        http: reqwest::Client::new(),
    };
    let ctx = AppContext {
        tracker: Some(link),
        ..base
    };
    let f = seeded(dir, Arc::new(ctx)).await;
    let bearer = f.token("alice", &[ApiScope::TrackerRead]).await;
    for path in ["/issues", "/issues/1", "/issues/1/comments"] {
        f.get(path, &bearer).await;
        let calls = std::mem::take(&mut *seen.lock().unwrap());
        assert!(!calls.is_empty(), "{path}");
        for uri in calls {
            let url = reqwest::Url::parse(&format!("http://tracker{uri}")).unwrap();
            let sent = url.query_pairs().find(|(key, _)| key == VIEWER_PARAM).unwrap().1;
            assert_eq!(
                serde_json::from_str::<Viewer>(&sent).unwrap(),
                Viewer::public(),
                "{uri}"
            );
        }
    }
}

/// With a dry run as with a write, and for a developer, who may delete it.
#[tokio::test]
async fn a_comment_is_not_of_whoever_takes_the_name_of_its_author() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    let number = fx.file(&alice, "one", "").await;
    let dave = fx.token("dave", &[ApiScope::TrackerWrite]).await;
    let comments = format!("/issues/{number}/comments");
    let said = fx.post(&comments, &dave, json!({ "body": "first" })).await;
    assert_eq!(said.status, StatusCode::CREATED, "{}", said.body);
    let path = format!("{comments}/{}", json(&said)["id"].as_str().unwrap());
    let edit = async |bearer: &str, query: &str| {
        fx.patch(&format!("{path}{query}"), bearer, json!({ "body": "mine" }), None)
            .await
            .status
    };
    for query in ["?dry_run=true", ""] {
        assert_eq!(edit(&dave, query).await, StatusCode::OK, "{query}");
    }

    gitquarry_core::auth::domain::user::delete(&fx.ctx, "dave")
        .await
        .unwrap();
    account(&fx.ctx, "dave", None).await;
    let developer = Some(Permission::Developer);
    let _ = gitquarry_core::domain::repo::set_permission(&fx.ctx, &fx.repo, "dave", developer, Locale::En)
        .await
        .unwrap();
    let second = fx.token("dave", &[ApiScope::TrackerWrite]).await;
    for query in ["?dry_run=true", ""] {
        assert_eq!(edit(&second, query).await, StatusCode::FORBIDDEN, "{query}");
    }
}
