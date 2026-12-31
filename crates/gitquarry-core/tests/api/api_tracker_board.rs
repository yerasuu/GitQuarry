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
use gitquarry_core::tracker_client;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, account, blank_board, send, serve_core_tracker_api, spawn_tracker};
use gitquarry_wire::tracker::Viewer;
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

    async fn delete(&self, path: &str, bearer: &str) -> Page {
        self.call(Method::DELETE, path, Some(bearer), None, None).await
    }

    async fn patch(&self, path: &str, bearer: &str, body: Value, if_match: Option<&str>) -> Page {
        self.call(Method::PATCH, path, Some(bearer), Some(body), if_match).await
    }

    /// Files an issue and answers its number.
    async fn file(&self, bearer: &str, title: &str) -> u64 {
        let page = self.post("/issues", bearer, json!({ "title": title })).await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        json(&page)["number"].as_u64().unwrap()
    }

    /// Replaces the starting columns with `names`, without the permission the API
    /// asks for that.
    async fn columns(&self, names: &[&str]) {
        blank_board(&self.ctx, &self.repo).await;
        let link = self.ctx.tracker.as_ref().unwrap();
        for name in names {
            assert!(
                tracker_client::add_board_column(link, &self.repo, &Viewer::public(), name)
                    .await
                    .unwrap()
            );
        }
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
    for path in ["/milestones", "/board"] {
        let page = fx.call(Method::GET, path, None, None, None).await;
        assert_eq!(page.status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(code(&page), "unauthenticated");
    }

    let repo_only = fx.token("alice", &[ApiScope::RepoAdmin]).await;
    for path in ["/milestones", "/board"] {
        assert_eq!(fx.get(path, &repo_only).await.status, StatusCode::FORBIDDEN, "{path}");
    }

    let read = fx.token("alice", &[ApiScope::TrackerRead]).await;
    let page = fx.post("/milestones", &read, json!({ "title": "x" })).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    let bob = fx.token("bob", &[ApiScope::TrackerWrite]).await;
    let page = fx.post("/milestones", &bob, json!({ "title": "x" })).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(fx.get("/milestones", &bob).await.status, StatusCode::OK);
    assert_eq!(fx.get("/board", &bob).await.status, StatusCode::OK);

    let eve = fx.token("eve", &[ApiScope::TrackerWrite]).await;
    for path in ["/milestones", "/board"] {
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
        fx.get("/board", &alice).await,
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

/// The ids of the cards of column `index`, in order.
fn cards(board: &Value, index: usize) -> Vec<u64> {
    board["columns"][index]["cards"]
        .as_array()
        .unwrap()
        .iter()
        .map(|card| card["id"].as_u64().unwrap())
        .collect()
}

#[tokio::test]
async fn the_board_takes_cards_moves_them_and_lets_them_go() {
    let fx = fixture(true).await;
    let dave = fx.token("dave", &[ApiScope::TrackerWrite]).await;
    let bob = fx.token("bob", &[ApiScope::TrackerRead]).await;

    let page = fx.get("/board", &bob).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let names: Vec<Value> = json(&page)["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|column| column["name"].clone())
        .collect();
    assert_eq!(names, ["To do", "In progress", "To review", "Done"]);
    fx.columns(&["Todo", "Doing"]).await;
    let issue = fx.file(&dave, "bug").await;

    for bad in [
        json!({ "type": "issue", "number": issue, "actor": "alice" }),
        json!({ "type": "issue" }),
        json!({ "type": "issue", "number": 0 }),
        json!({ "type": "note", "text": "  " }),
        json!({ "type": "card" }),
    ] {
        let page = fx.post("/board/columns/0/cards", &dave, bad).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    }
    let page = fx
        .post(
            "/board/columns/0/cards",
            &dave,
            json!({ "type": "issue", "number": 999 }),
        )
        .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    for path in [
        "/board/columns/9/cards",
        "/board/columns/x/cards",
        "/board/columns/01/cards",
    ] {
        let page = fx.post(path, &dave, json!({ "type": "note", "text": "n" })).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{path}: {}", page.body);
    }

    let dry = fx
        .post(
            "/board/columns/0/cards?dry_run=true",
            &dave,
            json!({ "type": "issue", "number": issue }),
        )
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    assert!(json(&dry)["columns"][0]["cards"][0]["id"].is_null());
    assert!(
        json(&fx.get("/board", &dave).await)["columns"][0]["cards"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let page = fx
        .post(
            "/board/columns/0/cards",
            &dave,
            json!({ "type": "issue", "number": issue }),
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let location = format!("/_api/v1/repos/{}/board", fx.repo);
    assert_eq!(page.headers[header::LOCATION], location.as_str());
    let board = json(&page);
    assert_eq!(board["columns"][0]["name"], "Todo");
    assert_eq!(board["columns"][0]["cards"][0]["type"], "issue");
    assert_eq!(board["columns"][0]["cards"][0]["number"], issue);
    let issue_card = cards(&board, 0)[0];

    let page = fx
        .post(
            "/board/columns/0/cards",
            &dave,
            json!({ "type": "issue", "number": issue }),
        )
        .await;
    assert_eq!(
        page.status,
        StatusCode::BAD_REQUEST,
        "an issue is on the board once: {}",
        page.body
    );

    let page = fx
        .post(
            "/board/columns/0/cards",
            &dave,
            json!({ "type": "note", "text": " remember " }),
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let board = json(&page);
    assert_eq!(board["columns"][0]["cards"][1]["text"], "remember");
    let note = cards(&board, 0)[1];

    let move_path = |id: u64| format!("/board/cards/{id}/move");
    let page = fx.post(&move_path(note), &dave, json!({ "column": 1 })).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(cards(&json(&page), 0), [issue_card]);
    assert_eq!(cards(&json(&page), 1), [note]);
    let page = fx
        .post(&move_path(issue_card), &dave, json!({ "column": 1, "position": 0 }))
        .await;
    assert_eq!(cards(&json(&page), 1), [issue_card, note], "{}", page.body);
    let dry = fx
        .post(
            &format!("{}?dry_run=true", move_path(note)),
            &dave,
            json!({ "column": 0 }),
        )
        .await;
    assert_eq!(cards(&json(&dry), 0), [note], "{}", dry.body);
    assert_eq!(cards(&json(&fx.get("/board", &dave).await), 1), [issue_card, note]);

    for (path, body) in [
        (move_path(note), json!({ "column": 9 })),
        (move_path(999), json!({ "column": 0 })),
    ] {
        let page = fx.post(&path, &dave, body).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{path}: {}", page.body);
    }
    let page = fx
        .post(&move_path(note), &dave, json!({ "column": 0, "actor": "alice" }))
        .await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    let page = fx.post("/board/cards/x/move", &dave, json!({ "column": 0 })).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);

    let page = fx.delete(&format!("/board/cards/{note}"), &dave).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(cards(&json(&page), 1), [issue_card]);
    assert_eq!(
        fx.delete(&format!("/board/cards/{note}"), &dave).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(fx.get(&format!("/issues/{issue}"), &dave).await.status, StatusCode::OK);

    let read_only = fx
        .post("/board/columns/0/cards", &bob, json!({ "type": "note", "text": "n" }))
        .await;
    assert_eq!(read_only.status, StatusCode::FORBIDDEN, "{}", read_only.body);

    let log = trail(&fx).await;
    for action in ["board.card.add", "board.card.move", "board.card.remove"] {
        assert!(
            log.contains(&("dave".into(), action.into(), "alice/proj/board".into())),
            "{action}: {log:?}"
        );
    }
}

#[tokio::test]
async fn a_card_entering_a_bound_column_moves_the_issue_as_the_tokens_owner() {
    let fx = fixture(true).await;
    let dave = fx.token("dave", &[ApiScope::TrackerWrite]).await;
    fx.columns(&["Todo", "Done"]).await;
    let issue = fx.file(&dave, "bug").await;
    let link = fx.ctx.tracker.as_ref().unwrap();
    let state = "closed";
    assert!(
        tracker_client::set_board_column_settings(link, &fx.repo, &Viewer::public(), 1, Some(state), None)
            .await
            .unwrap()
    );
    let page = fx
        .post(
            "/board/columns/0/cards",
            &dave,
            json!({ "type": "issue", "number": issue }),
        )
        .await;
    let card = cards(&json(&page), 0)[0];
    let page = fx
        .post(&format!("/board/cards/{card}/move"), &dave, json!({ "column": 1 }))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["columns"][1]["bound_state"], state);
    let issue = json(&fx.get(&format!("/issues/{issue}"), &dave).await);
    assert_eq!(issue["state"], state);
    assert_eq!(issue["status"], "closed");
    assert_eq!(issue["closed_by"], "dave");
    let log = trail(&fx).await;
    assert!(
        log.contains(&(
            "dave".into(),
            "issue.transition".into(),
            format!("alice/proj#{}", issue["number"])
        )),
        "{log:?}"
    );
}

#[tokio::test]
async fn the_board_schema_holds_the_fields_an_answer_sends() {
    let fx = fixture(true).await;
    let dave = fx.token("dave", &[ApiScope::TrackerWrite]).await;
    fx.columns(&["Todo"]).await;
    fx.post("/board/columns/0/cards", &dave, json!({ "type": "note", "text": "n" }))
        .await;
    let app = axum::Router::new()
        .merge(api::router(&fx.ctx))
        .with_state(Arc::clone(&fx.ctx));
    let request = Request::get("/_api/v1/openapi.json")
        .header(header::HOST, "gq.example")
        .header(header::AUTHORIZATION, &dave)
        .body(Body::empty())
        .unwrap();
    let spec: Value = serde_json::from_str(&send(&app, request).await.body).unwrap();
    let schemas = &spec["components"]["schemas"];
    let keys = |object: &Value| -> Vec<String> {
        let mut names: Vec<String> = object.as_object().unwrap().keys().cloned().collect();
        names.sort();
        names
    };
    let board = json(&fx.get("/board", &dave).await);
    let envelope = keys(&schemas["Resource"]["properties"]);
    let own = keys(&schemas["Board"]["allOf"][1]["properties"]);
    let mut sent = keys(&board);
    sent.retain(|name| !envelope.contains(name));
    assert_eq!(own, sent);
    let column = &schemas["Board"]["allOf"][1]["properties"]["columns"]["items"]["properties"];
    assert_eq!(keys(column), keys(&board["columns"][0]));
    let card = &column["cards"]["items"]["properties"];
    assert!(
        keys(&board["columns"][0]["cards"][0])
            .iter()
            .all(|name| card.get(name).is_some())
    );
}

/// Gives a stored issue or milestone a status no version writes: it still
/// decrypts, but can't be parsed.
async fn damage(fx: &Fixture, kind: &str, number: u64) {
    let collection = s3db::Collection::new_owned(format!("repos/{}/{kind}", fx.repo));
    let (backend, name) = (fx.ctx.backend(), number.to_string());
    let (record, etag) = collection
        .get::<Value>(backend.as_ref(), &fx.ctx.cipher, &name)
        .await
        .unwrap();
    let mut record = record.unwrap();
    record["status"] = json!("Archived");
    let _ = collection
        .put(backend.as_ref(), &fx.ctx.cipher, &name, &record, etag.as_deref())
        .await
        .unwrap();
}

/// One damaged issue or milestone took the whole list down with it (#918). An
/// issue may be confidential, which this token may not see, so only its absence shows.
#[tokio::test]
async fn damaged_issues_and_milestones_do_not_take_the_rest_down() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    for title in ["one", "two", "three"] {
        fx.file(&alice, title).await;
        fx.open_milestone(&alice, title).await;
    }
    damage(&fx, "issues", 2).await;

    for path in ["/issues", "/issues?q=milestone:two"] {
        let page = fx.get(path, &alice).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        assert_eq!(json(&page)["unreadable"], 0, "{path}: {}", page.body);
    }
    assert_eq!(numbers(&fx.get("/issues", &alice).await), [3, 1]);
    assert_eq!(fx.get("/issues/2", &alice).await.status, StatusCode::NOT_FOUND);
    assert_eq!(json(&fx.get("/milestones", &alice).await)["unreadable"], 0);

    damage(&fx, "milestones", 1).await;
    let page = fx.get("/milestones", &alice).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(json(&page)["unreadable"], 1, "{}", page.body);
    let mut left = numbers(&page);
    left.sort_unstable();
    assert_eq!(left, [2, 3]);
    let page = fx.get("/issues?q=milestone:one", &alice).await;
    assert_eq!(
        json(&page)["unreadable"],
        1,
        "milestone \"one\" may be the damaged one: {}",
        page.body
    );
}

/// Failing to decrypt means the wrong key or a swapped object, which leaving
/// the record out would hide.
#[tokio::test]
async fn an_issue_or_milestone_that_does_not_decrypt_still_fails_its_list() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    fx.file(&alice, "one").await;
    fx.open_milestone(&alice, "one").await;
    for kind in ["issues", "milestones"] {
        let (backend, key) = (fx.ctx.backend(), format!("repos/{}/{kind}/1.json", fx.repo));
        let (_sealed, etag) = backend.get(&key).await.unwrap();
        assert!(etag.is_some(), "nothing at {key}");
        let _ = backend
            .put_cas(&key, b"not sealed".to_vec(), etag.as_deref())
            .await
            .unwrap();
        let page = fx.get(&format!("/{kind}"), &alice).await;
        assert!(page.status.is_server_error(), "{kind}: {} {}", page.status, page.body);
    }
}
