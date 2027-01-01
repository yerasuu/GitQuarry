//! `/_api/v1/repos/{uid}/tracker/settings` and `.../board/columns…` as a client
//! sees them, through `api::router` with a real `gitquarry-tracker` behind it:
//! what a change leaves stored and audited, who may, and what is refused with
//! nothing written.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Edit, EditOutcome, Lifetime, Selection};
use gitquarry_core::auth::domain::user as accounts;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::auth::token_permissions::{Level, Permissions, Subject};
use gitquarry_core::config::ApiSection;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::{Label, OwnerRef, RepoConfig, Visibility};
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, audit, settings};
use gitquarry_core::tracker_client;
use gitquarry_i18n::Locale;
use gitquarry_test_support::counted::Counted;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::namespaces::group_of;
use gitquarry_test_support::{Page, account, ctx, send, serve_core_tracker_api, spawn_tracker};
use gitquarry_wire::tracker::{CardRefDto, Viewer};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const SETTINGS: &[(Subject, Level)] = &[
    (Subject::Contents, Level::Read),
    (Subject::TrackerSettings, Level::Write),
];

/// What it takes to change the states, priorities and kinds as well.
const LISTS: &[(Subject, Level)] = &[
    (Subject::Contents, Level::Read),
    (Subject::TrackerSettings, Level::Write),
    (Subject::Issues, Level::Write),
    (Subject::ConfidentialIssues, Level::Write),
];

struct World {
    dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    proj: Arc<ResolvedRepo>,
}

/// Private `alice/proj`, with `mia` a maintainer, `bob` a developer, `carol` a
/// reporter and `gus` a guest.
async fn world(tracker: bool) -> World {
    let dir = tempfile::tempdir().unwrap();
    let section = ApiSection {
        requests_per_minute: 1200,
        ..ApiSection::default()
    };
    let base = AppContext {
        api_limits: ApiLimits::new(&section),
        ..ctx(dir.path())
    };
    let ctx = if tracker {
        let (_, link, port) = spawn_tracker(&base).await;
        let ctx = Arc::new(AppContext {
            tracker: Some(link),
            ..base
        });
        serve_core_tracker_api(Arc::clone(&ctx), port).await;
        ctx
    } else {
        Arc::new(base)
    };
    let alice = account(&ctx, "alice", None).await;
    let owner = Some(OwnerRef::User(alice.uid));
    let proj = repo::create(&ctx, "alice/proj", None, owner, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    for (user, permission) in [
        ("mia", Permission::Maintainer),
        ("bob", Permission::Developer),
        ("carol", Permission::Reporter),
        ("gus", Permission::Guest),
    ] {
        account(&ctx, user, None).await;
        let _ = repo::set_permission(&ctx, &proj.uid, user, Some(permission), Locale::En)
            .await
            .unwrap();
    }
    World {
        dir,
        ctx,
        proj: Arc::new(proj),
    }
}

async fn change(ctx: &AppContext, repo: &ResolvedRepo, edit: impl FnOnce(&mut RepoConfig)) {
    let (mut config, etag) = repo.remote.get_repo_config().await.unwrap();
    edit(&mut config);
    let backend = ctx.backend();
    let _ = settings::put_repo_config(
        backend.as_ref(),
        repo.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
}

/// The uid and bearer of a token of `username`'s with `held` on `repo`, confined to
/// `paths` there unless that is empty.
async fn made(
    ctx: &AppContext,
    username: &str,
    repo: &Uid,
    ceiling: Permission,
    held: &[(Subject, Level)],
    paths: &[&str],
) -> (Uid, String) {
    let (user, _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    let mut grant = ApiGrant {
        permissions: held.iter().copied().collect(),
        ..ApiGrant::default()
    };
    if !paths.is_empty() {
        let paths = paths.iter().map(ToString::to_string).collect::<BTreeSet<_>>();
        grant.paths.insert(repo.clone(), paths);
    }
    let repos = BTreeMap::from([(repo.clone(), ceiling)]);
    let made = pat::create_api(ctx, &user.unwrap().uid, "agent", repos, grant, Lifetime::Default).await;
    let (token, secret) = made.unwrap().unwrap();
    (token.uid, format!("Bearer {secret}"))
}

async fn call(
    ctx: &Arc<AppContext>,
    method: Method,
    uri: &str,
    bearer: &str,
    body: &Value,
    headers: &[(&str, &str)],
) -> Page {
    let app = axum::Router::new().merge(api::router(ctx)).with_state(Arc::clone(ctx));
    let mut request = Request::builder()
        .method(method)
        .uri(format!("/_api/v1/repos/{uri}"))
        .header(header::HOST, "gq.example")
        .header(header::AUTHORIZATION, bearer);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = if body.is_null() {
        Body::empty()
    } else {
        Body::from(body.to_string())
    };
    send(&app, request.body(body).unwrap()).await
}

impl World {
    async fn token(&self, username: &str) -> String {
        made(&self.ctx, username, &self.proj.uid, Permission::Owner, LISTS, &[])
            .await
            .1
    }

    async fn send(&self, method: Method, bearer: &str, path: &str, body: &Value) -> Page {
        let uri = format!("{}/{path}", self.proj.uid);
        call(&self.ctx, method, &uri, bearer, body, &[]).await
    }

    async fn get(&self, bearer: &str, path: &str) -> Page {
        self.send(Method::GET, bearer, path, &Value::Null).await
    }

    async fn patch(&self, bearer: &str, path: &str, body: &Value) -> Page {
        self.send(Method::PATCH, bearer, path, body).await
    }

    async fn post(&self, bearer: &str, path: &str, body: &Value) -> Page {
        self.send(Method::POST, bearer, path, body).await
    }

    async fn delete(&self, bearer: &str, path: &str) -> Page {
        self.send(Method::DELETE, bearer, path, &Value::Null).await
    }

    async fn config(&self) -> RepoConfig {
        self.proj.remote.get_repo_config().await.unwrap().0
    }

    /// The names of the board's columns, as the tracker has them.
    async fn columns(&self) -> Vec<String> {
        let link = self.ctx.tracker.as_ref().unwrap();
        let board = tracker_client::get_board(link, &self.proj.uid, &Viewer::public())
            .await
            .unwrap();
        board.columns.into_iter().map(|column| column.name).collect()
    }

    /// The instance's trail of `alice/proj`, oldest first, as action and detail.
    async fn trail(&self) -> Vec<(String, String)> {
        let entries = audit::list_recent(&self.ctx.backend(), &self.ctx.cipher).await.unwrap();
        let mut trail: Vec<_> = entries
            .into_iter()
            .filter(|entry| entry.target == "alice/proj")
            .map(|entry| (entry.action, entry.detail.unwrap_or_default()))
            .collect();
        trail.reverse();
        trail
    }

    /// A server with its caches over `backend`, on the same tracker.
    fn server(&self, backend: Arc<dyn Backend>) -> Arc<AppContext> {
        Arc::new(AppContext {
            backend: Arc::new(s3db::CachedBackend::new(backend, s3db::CacheConfig::default())),
            cipher: Arc::clone(&self.ctx.cipher),
            tracker: self.ctx.tracker.clone(),
            ..ctx(&self.dir.path().join("server"))
        })
    }
}

fn parsed(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap_or_else(|e| panic!("{e}: {}", page.body))
}

#[track_caller]
fn assert_error(page: &Page, status: StatusCode, code: &str, what: &str) {
    assert_eq!(page.status, status, "{what}: {}", page.body);
    assert_eq!(parsed(page)["code"], code, "{what}: {}", page.body);
}

#[track_caller]
fn assert_ok(page: &Page) -> Value {
    assert!(page.status.is_success(), "{}: {}", page.status, page.body);
    parsed(page)
}

fn etag(page: &Page) -> String {
    page.headers[header::ETAG].to_str().unwrap().to_string()
}

/// Whether the trail holds exactly `expected`, in any order within a write.
#[track_caller]
fn assert_trail(trail: &[(String, String)], expected: &[(&str, &str)]) {
    assert_eq!(trail.len(), expected.len(), "{trail:?}");
    for (action, detail) in expected {
        assert!(
            trail
                .iter()
                .any(|(recorded, told)| recorded == action && told.contains(detail) && told.contains("by=token:")),
            "no {action} {detail}: {trail:?}"
        );
    }
}

#[tokio::test]
async fn a_maintainer_changes_every_list_and_each_change_is_audited() {
    let w = world(true).await;
    let mia = w.token("mia").await;
    let before = assert_ok(&w.get(&mia, "tracker/settings").await);
    assert_eq!(before["labels"], json!([]));
    assert_eq!(
        before["states"],
        json!([
            { "id": "open", "name": "Open", "terminal": false },
            { "id": "closed", "name": "Closed", "terminal": true },
        ])
    );
    assert_eq!(before["priorities"][0], json!({ "id": "urgent", "name": "Urgent" }));
    assert_eq!(before["kinds"][0], json!({ "id": "epic", "name": "Epic", "level": 1 }));
    assert_eq!(before["permission"], "maintainer");

    let asked = json!({
        "labels": [{ "name": "ui", "color": "#00FF00" }, { "name": "bug", "color": "#ff0000" }],
        "states": [
            { "id": "open", "name": "To do", "terminal": false },
            { "id": "review", "name": "Review", "terminal": false },
            { "id": "closed", "name": "Closed", "terminal": true },
        ],
        "priorities": [{ "id": "now", "name": "Now" }],
        "kinds": [{ "id": "epic", "name": "Epic", "level": 1 }, { "id": "chore", "name": "Chore" }],
    });
    let dry = assert_ok(&w.patch(&mia, "tracker/settings?dry_run=true", &asked).await);
    assert_eq!(dry["priorities"], asked["priorities"]);
    assert_eq!(assert_ok(&w.get(&mia, "tracker/settings").await), before);
    assert!(w.trail().await.is_empty());

    let page = w.patch(&mia, "tracker/settings", &asked).await;
    let answer = assert_ok(&page);
    let read = w.get(&mia, "tracker/settings").await;
    assert_eq!((&answer, etag(&page)), (&parsed(&read), etag(&read)));
    assert_eq!(
        answer["labels"],
        json!([{ "name": "bug", "color": "#ff0000" }, { "name": "ui", "color": "#00FF00" }])
    );
    assert_eq!(answer["states"], asked["states"]);
    assert_eq!(
        answer["kinds"][1],
        json!({ "id": "chore", "name": "Chore", "level": null })
    );
    let every = [
        ("repo.set_labels", "bug, ui"),
        ("repo.set_workflow_states", "open, review, closed"),
        ("repo.set_issue_priorities", "now"),
        ("repo.set_issue_kinds", "epic, chore"),
    ];
    assert_trail(&w.trail().await, &every);

    // `null` and what isn't there leave a list alone; the same again is no change.
    for body in [json!({}), json!({ "labels": null, "kinds": null }), asked] {
        assert_ok(&w.patch(&mia, "tracker/settings", &body).await);
    }
    assert_eq!(w.trail().await.len(), 4);

    let emptied = json!({ "labels": [], "priorities": [], "kinds": [] });
    let answer = assert_ok(&w.patch(&mia, "tracker/settings", &emptied).await);
    assert_eq!(answer["labels"], json!([]));
    assert_eq!(
        (&answer["priorities"], &answer["kinds"]),
        (&before["priorities"], &before["kinds"])
    );
    assert!(w.config().await.issue_kinds.is_empty());
    assert_eq!(w.trail().await.len(), 7);
}

#[tokio::test]
async fn what_an_issue_has_is_not_dropped() {
    let w = world(true).await;
    let mia = w.token("mia").await;
    let (_, files) = made(
        &w.ctx,
        "bob",
        &w.proj.uid,
        Permission::Owner,
        &[(Subject::Issues, Level::Write)],
        &[],
    )
    .await;
    let issue = json!({ "title": "x", "priority": "low", "kind": "bug" });
    assert_ok(&w.post(&files, "issues", &issue).await);
    let before = w.config().await;
    let closed = json!({ "id": "closed", "name": "Closed", "terminal": true });
    let done = json!({ "id": "open", "name": "Open", "terminal": true });
    let new = json!({ "id": "new", "name": "New", "terminal": false });
    for (field, list) in [
        ("states", json!([new, closed])),
        ("states", json!([new, closed, done])),
        ("priorities", json!([{ "id": "high", "name": "High" }])),
        ("kinds", json!([{ "id": "epic", "name": "Epic" }])),
    ] {
        for query in ["", "?dry_run=true"] {
            let body = json!({ field: list, "labels": [{ "name": "bug", "color": "#ff0000" }] });
            let page = w.patch(&mia, &format!("tracker/settings{query}"), &body).await;
            assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", field);
            assert!(page.body.contains(&format!("`{field}`")), "{}", page.body);
        }
    }
    assert_eq!(w.config().await, before);
    let kept = json!({
        "priorities": [{ "id": "low", "name": "Whenever" }],
        "kinds": [{ "id": "bug", "name": "Defect" }],
    });
    assert_ok(&w.patch(&mia, "tracker/settings", &kept).await);
    // Back on the defaults, which don't have it.
    let own = json!({ "priorities": [{ "id": "low", "name": "Low" }, { "id": "own", "name": "Own" }] });
    assert_ok(&w.patch(&mia, "tracker/settings", &own).await);
    let issue = json!({ "title": "y", "priority": "own" });
    assert_ok(&w.post(&files, "issues", &issue).await);
    let page = w.patch(&mia, "tracker/settings", &json!({ "priorities": [] })).await;
    assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", "defaults");
}

/// That an entry can't go says that some issue has it, which may be a confidential
/// one: a token that isn't shown those is refused before, in the same words.
#[tokio::test]
async fn a_token_not_shown_every_issue_learns_nothing_of_what_they_have() {
    let w = world(true).await;
    let uid = &w.proj.uid;
    let settings = (Subject::TrackerSettings, Level::Write);
    let issues = |level| (Subject::Issues, level);
    let confidential = |level| (Subject::ConfidentialIssues, level);
    let (read, write) = (Level::Read, Level::Write);
    let mut short = Vec::new();
    for held in [
        &[(Subject::Contents, write), settings][..],
        &[(Subject::Contents, write), settings, confidential(write)],
        &[settings, issues(write)],
        &[settings, issues(write), confidential(read)],
        &[settings, issues(read), confidential(write)],
    ] {
        short.push(made(&w.ctx, "alice", uid, Permission::Owner, held, &[]).await.1);
    }
    let alice = w.token("alice").await;
    let state = |id: &str, terminal: bool| json!({ "id": id, "name": id, "terminal": terminal });
    let all = json!({
        "states": [state("open", false), state("qa", false), state("closed", true)],
        "priorities": [{ "id": "low", "name": "Low" }, { "id": "own", "name": "Own" }],
        "kinds": [{ "id": "bug", "name": "Bug" }, { "id": "own", "name": "Own" }],
    });
    assert_ok(&w.patch(&alice, "tracker/settings", &all).await);
    let drops = [
        json!({ "states": [state("open", false), state("closed", true)] }),
        json!({ "states": [state("open", false), state("qa", true), state("closed", true)] }),
        json!({ "priorities": [{ "id": "low", "name": "Low" }] }),
        json!({ "kinds": [] }),
    ];
    let others = [
        all.clone(),
        json!({ "kinds": [{ "id": "-", "name": "" }] }),
        json!({ "labels": [], "priorities": all["priorities"] }),
    ];
    let before = w.config().await;
    let answers = async || {
        let mut answers = Vec::new();
        for bearer in &short {
            for body in drops.iter().chain(&others) {
                for query in ["?dry_run=true", ""] {
                    let page = w.patch(bearer, &format!("tracker/settings{query}"), body).await;
                    assert_error(&page, StatusCode::FORBIDDEN, "forbidden", &body.to_string());
                    assert!(page.body.contains("confidential_issues:write"), "{}", page.body);
                    answers.push(page.body);
                }
            }
        }
        answers
    };
    let without = answers().await;
    for body in &drops {
        assert_ok(&w.patch(&alice, "tracker/settings?dry_run=true", body).await);
    }
    let hidden = json!({ "title": "x", "priority": "own", "kind": "own", "confidential": true });
    let page = w.post(&alice, "issues", &hidden).await;
    let number = assert_ok(&page)["number"].clone();
    let moved = json!({ "type": "issue", "number": number });
    assert_ok(
        &w.patch(&alice, "board/columns/1", &json!({ "bound_state": "qa" }))
            .await,
    );
    assert_ok(&w.post(&alice, "board/columns/1/cards", &moved).await);
    for body in &drops {
        let page = w.patch(&alice, "tracker/settings?dry_run=true", body).await;
        assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", &body.to_string());
    }
    assert_eq!(answers().await, without);
    assert_eq!(w.config().await, before);

    let label = json!({ "labels": [{ "name": "x", "color": "#ff0000" }] });
    for bearer in &short {
        assert_ok(&w.get(bearer, "tracker/settings").await);
        assert_ok(&w.patch(bearer, "tracker/settings", &label).await);
    }
}

/// Issues may have been filed while there was a tracker to file them in.
#[tokio::test]
async fn without_a_tracker_every_entry_counts_as_held() {
    let w = world(false).await;
    let mia = w.token("mia").await;
    let dropped = json!({ "kinds": [{ "id": "bug", "name": "Bug" }] });
    let page = w.patch(&mia, "tracker/settings", &dropped).await;
    assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", "kinds");
    let mut priorities = assert_ok(&w.get(&mia, "tracker/settings").await)["priorities"].clone();
    priorities
        .as_array_mut()
        .unwrap()
        .push(json!({ "id": "none-yet", "name": "Never" }));
    assert_ok(
        &w.patch(&mia, "tracker/settings", &json!({ "priorities": priorities }))
            .await,
    );

    for page in [
        w.get(&mia, "board/columns").await,
        w.post(&mia, "board/columns", &json!({ "name": "x" })).await,
        w.patch(&mia, "board/columns/0", &json!({ "name": "x" })).await,
        w.delete(&mia, "board/columns/0").await,
    ] {
        assert_error(&page, StatusCode::SERVICE_UNAVAILABLE, "tracker_unavailable", "columns");
    }
}

#[tokio::test]
async fn a_list_that_can_not_be_leaves_every_other_as_it_was() {
    let w = world(true).await;
    let mia = w.token("mia").await;
    let label = |name: &str| json!([{ "name": name, "color": "#ff0000" }]);
    let choice = |id: &str, name: &str| json!([{ "id": id, "name": name }]);
    let states = |id: &str, name: &str| {
        json!([
            { "id": "open", "name": "Open", "terminal": false },
            { "id": "closed", "name": "Closed", "terminal": true },
            { "id": id, "name": name, "terminal": false },
        ])
    };
    let many = |count: usize| -> Vec<Value> {
        (0..count)
            .map(|n| json!({ "id": format!("e{n}"), "name": "x" }))
            .collect()
    };
    let many_labels: Vec<Value> = (0..501)
        .map(|n| json!({ "name": format!("l{n}"), "color": "#ff0000" }))
        .collect();
    let many_states: Vec<Value> = (0..33)
        .map(|n| json!({ "id": format!("s{n}"), "name": "x", "terminal": n == 0 }))
        .collect();
    let before = w.config().await;
    for (field, value) in [
        ("labels", label("")),
        ("labels", label(" bug")),
        ("labels", label("a,b")),
        ("labels", label("a\nb")),
        ("labels", label("a\0b")),
        ("labels", label(&"x".repeat(101))),
        ("labels", json!([{ "name": "bug", "color": "red" }])),
        ("labels", json!([{ "name": "bug", "color": "#ff0000;x:url(//e)" }])),
        ("labels", json!([{ "name": "bug", "color": "#ff00é" }])),
        ("labels", json!([{ "name": "bug" }])),
        ("labels", json!([{ "name": "bug", "color": "#ff0000", "id": "bug" }])),
        ("labels", json!(["bug"])),
        (
            "labels",
            json!([{ "name": "bug", "color": "#ff0000" }, { "name": "bug", "color": "#00ff00" }]),
        ),
        ("labels", json!(many_labels)),
        ("states", json!([])),
        ("states", json!([{ "id": "open", "name": "Open", "terminal": false }])),
        ("states", states("Review", "Review")),
        ("states", states("-x", "Review")),
        ("states", states("../x", "Review")),
        ("states", states("", "Review")),
        ("states", states("open", "Again")),
        ("states", states("review", "")),
        ("states", states("review", "a | terminal")),
        ("states", states("review", "a\nb | b")),
        ("states", states("review", " Review")),
        ("states", states("review", &"x".repeat(65))),
        ("states", json!([{ "id": "open", "name": "Open" }])),
        ("states", json!(many_states)),
        ("priorities", choice("none", "None")),
        ("priorities", choice("x", &"x".repeat(33))),
        ("priorities", choice("x", "a|b")),
        ("priorities", json!([{ "id": "x", "name": "X", "level": 1 }])),
        ("priorities", json!(many(17))),
        ("kinds", json!([{ "id": "x", "name": "X", "level": 0 }])),
        ("kinds", json!([{ "id": "x", "name": "X", "level": 17 }])),
        ("kinds", json!([{ "id": "x", "name": "X", "level": -1 }])),
        ("kinds", json!([{ "id": "x", "name": "X" }, { "id": "x", "name": "Y" }])),
        ("kinds", json!(many(17))),
        ("columns", json!([])),
        ("archived", json!(false)),
    ] {
        let mut body = json!({ "priorities": choice("fine", "Fine"), "labels": label("fine") });
        body[field] = value;
        for query in ["", "?dry_run=true"] {
            let page = w.patch(&mia, &format!("tracker/settings{query}"), &body).await;
            assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", &body.to_string());
        }
    }
    assert_eq!(w.config().await, before);
    assert!(w.trail().await.is_empty());

    // The settings page has no bound on a name, and one it left there may stay.
    let long = "x".repeat(150);
    let stored = Label {
        name: long.clone(),
        color: "#ff0000".to_string(),
    };
    change(&w.ctx, &w.proj, |config| config.labels.push(stored)).await;
    let beside = json!({ "labels": [{ "name": long, "color": "#00ff00" }, { "name": "bug", "color": "#ff0000" }] });
    assert_ok(&w.patch(&mia, "tracker/settings", &beside).await);
}

#[tokio::test]
async fn the_columns_are_added_changed_moved_and_removed() {
    let w = world(true).await;
    let bob = w.token("bob").await;
    let first = w.get(&bob, "board/columns").await;
    let before = assert_ok(&first);
    assert_eq!(
        before["columns"][0],
        json!({ "index": 0, "name": "To do", "bound_state": "open", "wip_limit": null })
    );
    assert_eq!(before["columns"].as_array().unwrap().len(), 4);

    let blocked = json!({ "name": " Blocked ", "bound_state": "open", "wip_limit": 3 });
    let dry = w.post(&bob, "board/columns?dry_run=true", &blocked).await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    assert_eq!(assert_ok(&w.get(&bob, "board/columns").await), before);
    let page = w.post(&bob, "board/columns", &blocked).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(
        page.headers[header::LOCATION],
        format!("/_api/v1/repos/{}/board/columns", w.proj.uid)
    );
    let read = w.get(&bob, "board/columns").await;
    assert_eq!((parsed(&page), etag(&page)), (parsed(&read), etag(&read)));
    assert_eq!(parsed(&page), parsed(&dry));
    assert_eq!(
        parsed(&page)["columns"][4],
        json!({ "index": 4, "name": "Blocked", "bound_state": "open", "wip_limit": 3 })
    );

    // Its cards go where it goes.
    let link = w.ctx.tracker.as_ref().unwrap();
    let note = CardRefDto::Note("n".to_string());
    tracker_client::add_board_card(link, &w.proj.uid, &Viewer::public(), 4, "bob", note)
        .await
        .unwrap();
    let edited = json!({ "name": "Stuck", "bound_state": null, "wip_limit": null, "position": 1 });
    let answer = assert_ok(&w.patch(&bob, "board/columns/4", &edited).await);
    assert_eq!(
        answer["columns"][1],
        json!({ "index": 1, "name": "Stuck", "bound_state": null, "wip_limit": null })
    );
    let board = tracker_client::get_board(link, &w.proj.uid, &Viewer::public())
        .await
        .unwrap();
    assert_eq!(board.columns[1].cards.len(), 1);
    assert_ok(&w.patch(&bob, "board/columns/1", &json!({ "position": 99 })).await);
    assert_eq!(
        w.columns().await,
        ["To do", "In progress", "To review", "Done", "Stuck"]
    );

    // The same again, or nothing at all, is no change.
    for body in [json!({}), json!({ "name": "Stuck", "wip_limit": null, "position": 4 })] {
        assert_ok(&w.patch(&bob, "board/columns/4", &body).await);
    }
    let page = w.delete(&bob, "board/columns/4").await;
    assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", "with a card");
    assert_ok(&w.delete(&bob, "board/columns/0?dry_run=true").await);
    assert_eq!(w.columns().await.len(), 5);
    assert_ok(&w.delete(&bob, "board/columns/0").await);
    assert_eq!(w.columns().await, ["In progress", "To review", "Done", "Stuck"]);
    assert_trail(
        &w.trail().await,
        &[
            ("board.add_column", "Blocked"),
            ("board.rename_column", "Stuck"),
            ("board.column_settings", ""),
            ("board.move_column", "column 4 to 1"),
            ("board.move_column", "column 1 to 4"),
            ("board.remove_column", "To do"),
        ],
    );
}

#[tokio::test]
async fn a_column_that_can_not_be_changes_nothing() {
    let w = world(true).await;
    let bob = w.token("bob").await;
    let before = w.columns().await;
    for body in [
        json!({ "name": "" }),
        json!({ "name": "  " }),
        json!({ "name": "a\nb" }),
        json!({ "name": "x".repeat(65) }),
        json!({ "name": null, "position": "first" }),
        json!({ "name": "x", "wip_limit": 0 }),
        json!({ "name": "x", "wip_limit": 1000 }),
        json!({ "name": "x", "wip_limit": -1 }),
        json!({ "name": "x", "bound_state": "nowhere" }),
        json!({ "name": "x", "bound_state": "" }),
        json!({ "name": "x", "cards": [] }),
        json!({ "name": "x", "index": 2 }),
    ] {
        for query in ["", "?dry_run=true"] {
            for page in [
                w.post(&bob, &format!("board/columns{query}"), &body).await,
                w.patch(&bob, &format!("board/columns/0{query}"), &body).await,
            ] {
                assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", &body.to_string());
            }
        }
    }
    let page = w.post(&bob, "board/columns", &json!({})).await;
    assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", "no name");
    for column in ["4", "00", "-1", "x", "99999999999999999999999"] {
        let path = format!("board/columns/{column}");
        for page in [
            w.patch(&bob, &path, &json!({ "name": "x" })).await,
            w.delete(&bob, &path).await,
        ] {
            assert_error(&page, StatusCode::NOT_FOUND, "not_found", column);
        }
    }
    assert_eq!(w.columns().await, before);
    assert!(w.trail().await.is_empty());

    for n in before.len()..16 {
        assert_ok(&w.post(&bob, "board/columns", &json!({ "name": format!("c{n}") })).await);
    }
    let page = w.post(&bob, "board/columns", &json!({ "name": "one more" })).await;
    assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", "a seventeenth");
    assert_eq!(w.columns().await.len(), 16);
}

/// A state deleted from the workflow stays written on its column, which must not
/// keep the board from changing.
#[tokio::test]
async fn a_column_bound_to_a_state_since_gone_keeps_no_other_from_changing() {
    let w = world(true).await;
    let mia = w.token("mia").await;
    let state = |id: &str, terminal: bool| json!({ "id": id, "name": id, "terminal": terminal });
    let with = json!({ "states": [state("open", false), state("qa", false), state("closed", true)] });
    assert_ok(&w.patch(&mia, "tracker/settings", &with).await);
    assert_ok(&w.patch(&mia, "board/columns/1", &json!({ "bound_state": "qa" })).await);
    let without = json!({ "states": [state("open", false), state("closed", true)] });
    assert_ok(&w.patch(&mia, "tracker/settings", &without).await);
    assert_ok(&w.patch(&mia, "board/columns/1", &json!({ "name": "QA" })).await);
    assert_ok(&w.patch(&mia, "board/columns/0", &json!({ "position": 2 })).await);
    let page = w.patch(&mia, "board/columns/3", &json!({ "bound_state": "qa" })).await;
    assert_error(&page, StatusCode::BAD_REQUEST, "invalid_parameter", "gone");
}

#[tokio::test]
async fn only_who_may_on_the_web_and_with_the_permission_over_the_whole_repo() {
    let w = world(true).await;
    let uid = &w.proj.uid;
    let every = ApiGrant {
        scopes: [ApiScope::RepoAdmin, ApiScope::RepoMerge, ApiScope::TrackerWrite].into(),
        ..ApiGrant::default()
    };
    let mut older: Vec<_> = every.translated().permissions.clone().into_iter().collect();
    older.retain(|(subject, _)| *subject != Subject::RepoCreate);
    older.push((Subject::Rules, Level::Write));
    let issues = &[(Subject::Issues, Level::Write)];
    let alone = &[(Subject::TrackerSettings, Level::Write)];
    let (owner, forbidden, missing) = (Permission::Owner, StatusCode::FORBIDDEN, StatusCode::NOT_FOUND);
    let ok = StatusCode::OK;
    let before = (w.config().await, w.columns().await);
    for (what, user, ceiling, held, paths, lists, columns) in [
        (
            "every other permission",
            "alice",
            owner,
            &older[..],
            &[][..],
            forbidden,
            forbidden,
        ),
        ("issues alone", "alice", owner, issues, &[], forbidden, forbidden),
        ("a maintainer's", "mia", owner, alone, &[], ok, ok),
        ("a developer's", "bob", owner, SETTINGS, &[], forbidden, ok),
        ("a reporter's", "carol", owner, SETTINGS, &[], forbidden, forbidden),
        ("a guest's", "gus", owner, SETTINGS, &[], missing, missing),
        (
            "a developer's ceiling",
            "alice",
            Permission::Developer,
            SETTINGS,
            &[],
            forbidden,
            ok,
        ),
        (
            "a reporter's ceiling",
            "alice",
            Permission::Reporter,
            SETTINGS,
            &[],
            forbidden,
            forbidden,
        ),
        (
            "confined to a path",
            "alice",
            owner,
            SETTINGS,
            &["src"],
            forbidden,
            forbidden,
        ),
        (
            "neither the code nor the issues",
            "alice",
            owner,
            &[(Subject::Releases, Level::Read)],
            &[],
            missing,
            missing,
        ),
    ] {
        let (_, bearer) = made(&w.ctx, user, uid, ceiling, held, paths).await;
        let label = json!({ "labels": [{ "name": "x", "color": "#ff0000" }] });
        for page in [
            w.get(&bearer, "tracker/settings").await,
            w.patch(&bearer, "tracker/settings?dry_run=true", &label).await,
        ] {
            assert_eq!(page.status, lists, "{what}: {}", page.body);
        }
        for page in [
            w.get(&bearer, "board/columns").await,
            w.post(&bearer, "board/columns?dry_run=true", &json!({ "name": "x" }))
                .await,
            w.patch(&bearer, "board/columns/0?dry_run=true", &json!({ "name": "x" }))
                .await,
            w.delete(&bearer, "board/columns/0?dry_run=true").await,
        ] {
            assert_eq!(page.status, columns, "{what}: {}", page.body);
        }
        // For real, where it isn't let through.
        if lists != ok {
            w.patch(&bearer, "tracker/settings", &label).await;
        }
        if columns != ok {
            w.post(&bearer, "board/columns", &json!({ "name": "x" })).await;
            w.delete(&bearer, "board/columns/0").await;
        }
        assert_eq!((w.config().await, w.columns().await), before, "{what}");
    }
}

/// As on the web: the settings pages save on an archived repo, its board doesn't.
#[tokio::test]
async fn an_archived_repo_keeps_its_board() {
    let w = world(true).await;
    let alice = w.token("alice").await;
    change(&w.ctx, &w.proj, |config| config.archived = true).await;
    let before = w.columns().await;
    for query in ["", "?dry_run=true"] {
        for page in [
            w.post(&alice, &format!("board/columns{query}"), &json!({ "name": "x" }))
                .await,
            w.patch(&alice, &format!("board/columns/0{query}"), &json!({ "name": "x" }))
                .await,
            w.delete(&alice, &format!("board/columns/0{query}")).await,
        ] {
            assert_error(&page, StatusCode::FORBIDDEN, "forbidden", "archived");
            assert!(page.body.contains("archived"), "{}", page.body);
        }
    }
    assert_eq!(w.columns().await, before);
    assert_ok(&w.get(&alice, "board/columns").await);
    let label = json!({ "labels": [{ "name": "x", "color": "#ff0000" }] });
    assert_ok(&w.patch(&alice, "tracker/settings", &label).await);
    assert!(w.config().await.archived);
}

#[tokio::test]
async fn if_match_and_the_idempotency_key_hold_a_change_to_what_was_seen() {
    let w = world(true).await;
    let mia = w.token("mia").await;
    let uri = |path: &str| format!("{}/{path}", w.proj.uid);
    let first = etag(&w.get(&mia, "tracker/settings").await);
    // What a push leaves in the config is no change of these.
    change(&w.ctx, &w.proj, |config| config.last_push = Some(1)).await;
    let body = json!({ "labels": [{ "name": "a", "color": "#ff0000" }] });
    let settings = uri("tracker/settings");
    let page = call(
        &w.ctx,
        Method::PATCH,
        &settings,
        &mia,
        &body,
        &[("if-match", first.as_str())],
    )
    .await;
    assert_ok(&page);
    let body = json!({ "labels": [] });
    let page = call(
        &w.ctx,
        Method::PATCH,
        &settings,
        &mia,
        &body,
        &[("if-match", first.as_str())],
    )
    .await;
    assert_error(&page, StatusCode::PRECONDITION_FAILED, "precondition_failed", "stale");
    assert_eq!(w.config().await.labels.len(), 1);

    let first = etag(&w.get(&mia, "board/columns").await);
    let column = uri("board/columns/0");
    let headers = [("if-match", first.as_str()), ("idempotency-key", "remove-to-do")];
    // A retry gets the first answer, and removes no second column.
    for _ in 0..2 {
        let page = call(&w.ctx, Method::DELETE, &column, &mia, &Value::Null, &headers).await;
        assert_ok(&page);
        assert_eq!(w.columns().await, ["In progress", "To review", "Done"]);
    }
    for (method, uri, body) in [
        (Method::DELETE, &column, Value::Null),
        (Method::PATCH, &column, json!({ "name": "x" })),
        (Method::POST, &uri("board/columns"), json!({ "name": "x" })),
    ] {
        let page = call(&w.ctx, method, uri, &mia, &body, &headers[..1]).await;
        assert_error(&page, StatusCode::PRECONDITION_FAILED, "precondition_failed", uri);
    }
    assert_eq!(w.columns().await, ["In progress", "To review", "Done"]);
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Loss {
    Nothing,
    Token,
    Account,
    /// To developer, enough for a column and not for the lists.
    Lowered,
    Grant,
    Archived,
    Repo,
}

async fn lose(ctx: &AppContext, proj: &ResolvedRepo, token: &Uid, loss: Loss) {
    let grant = |permission| repo::set_permission(ctx, &proj.uid, "mia", permission, Locale::En);
    match loss {
        Loss::Nothing => {}
        Loss::Token => pat::revoke(ctx, &proj.uid, token.as_str(), true).await.unwrap(),
        Loss::Account => accounts::delete(ctx, "mia").await.unwrap(),
        Loss::Lowered => {
            let _ = grant(Some(Permission::Developer)).await.unwrap();
        }
        Loss::Grant => {
            let _ = grant(None).await.unwrap();
        }
        Loss::Archived => change(ctx, proj, |config| config.archived = true).await,
        Loss::Repo => repo::delete(ctx, proj, "alice/proj").await.unwrap(),
    }
}

impl World {
    /// A `PATCH` of `mia`'s to a server where `action` happens once every check a dry
    /// run makes is done, right before her account is read again for the write, which
    /// comes before her token is.
    async fn patch_losing(
        &self,
        bearer: &str,
        path: &str,
        body: &Value,
        action: impl Future<Output = ()> + Send + 'static,
    ) -> Page {
        // Its first use is written down, which reads it once more.
        self.get(bearer, path).await;
        let key = ".conf/users/mia.json";
        let uri = format!("{}/{path}", self.proj.uid);
        let reads = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&reads);
        let counting = Interrupted::new(self.ctx.backend(), Before::Get, key, async {}).when(move || {
            seen.fetch_add(1, Ordering::SeqCst);
            false
        });
        let dry = format!("{uri}?dry_run=true");
        let page = call(&self.server(Arc::new(counting)), Method::PATCH, &dry, bearer, body, &[]).await;
        assert_ok(&page);

        let racing = Interrupted::new(self.ctx.backend(), Before::Get, key, action);
        let racing = Arc::new(racing.skipping(reads.load(Ordering::SeqCst)));
        let server = self.server(Arc::clone(&racing) as Arc<dyn Backend>);
        let page = call(&server, Method::PATCH, &uri, bearer, body, &[]).await;
        assert!(racing.happened().await, "{path}: not checked again for the write");
        page
    }
}

/// What lets the request through is taken away by another process once every check
/// of it is done, right before what it writes.
#[tokio::test]
async fn a_change_lands_only_if_it_still_may() {
    for loss in [
        Loss::Nothing,
        Loss::Token,
        Loss::Account,
        Loss::Lowered,
        Loss::Grant,
        Loss::Archived,
        Loss::Repo,
    ] {
        for (path, body) in [
            (
                "tracker/settings",
                json!({ "labels": [{ "name": "x", "color": "#ff0000" }] }),
            ),
            ("board/columns/0", json!({ "name": "Renamed" })),
        ] {
            let w = world(true).await;
            let (token, mia) = made(&w.ctx, "mia", &w.proj.uid, Permission::Owner, SETTINGS, &[]).await;
            let (elsewhere, proj, uid) = (Arc::clone(&w.ctx), Arc::clone(&w.proj), token.clone());
            let losing = async move { lose(&elsewhere, &proj, &uid, loss).await };
            let page = w.patch_losing(&mia, path, &body, losing).await;

            let is_list = path == "tracker/settings";
            let expected = match loss {
                Loss::Nothing => StatusCode::OK,
                Loss::Token | Loss::Account => StatusCode::UNAUTHORIZED,
                Loss::Lowered if is_list => StatusCode::FORBIDDEN,
                Loss::Lowered => StatusCode::OK,
                // The lists change on an archived repo, but not over a config that
                // is another now.
                Loss::Archived if is_list => StatusCode::CONFLICT,
                Loss::Archived => StatusCode::FORBIDDEN,
                Loss::Grant | Loss::Repo => StatusCode::NOT_FOUND,
            };
            assert_eq!(page.status, expected, "{path} {loss:?}: {}", page.body);
            let landed = if is_list {
                !w.config().await.labels.is_empty()
            } else {
                w.columns().await[0] == "Renamed"
            };
            assert_eq!(landed, expected == StatusCode::OK, "{path} {loss:?}");
            let audited = w
                .trail()
                .await
                .iter()
                .any(|(action, _)| action == "repo.set_labels" || action == "board.rename_column");
            assert_eq!(audited, landed, "{path} {loss:?}");
        }
    }
}

#[tokio::test]
async fn a_change_to_what_issues_hold_lands_only_if_the_token_is_still_shown_them() {
    let w = world(true).await;
    let (token, mia) = made(&w.ctx, "mia", &w.proj.uid, Permission::Owner, LISTS, &[]).await;
    let (owner, _) = access::get_user(w.ctx.backend().as_ref(), &w.ctx.cipher, "mia")
        .await
        .unwrap();
    let (elsewhere, owner) = (Arc::clone(&w.ctx), owner.unwrap().uid);
    let losing = async move {
        let change = Edit {
            permissions: Some(Permissions {
                levels: SETTINGS.iter().copied().collect(),
                ..Permissions::default()
            }),
            ..Edit::default()
        };
        let edited = pat::edit_confirmed(&elsewhere, &owner, token.as_str(), &change).await;
        assert!(matches!(edited.unwrap().0, EditOutcome::Edited(_)));
    };
    let body = json!({ "kinds": [{ "id": "own", "name": "Own" }] });
    let page = w.patch_losing(&mia, "tracker/settings", &body, losing).await;
    assert_error(&page, StatusCode::FORBIDDEN, "forbidden", "no longer shown them");
    assert!(w.config().await.issue_kinds.is_empty());
    assert!(w.trail().await.is_empty());
}

/// A column is only a position: with another one there by the time it is written,
/// the change isn't its.
#[tokio::test]
async fn a_change_to_the_columns_that_lands_first_wins() {
    let w = world(true).await;
    let (_, mia) = made(&w.ctx, "mia", &w.proj.uid, Permission::Owner, SETTINGS, &[]).await;
    let (elsewhere, uid) = (Arc::clone(&w.ctx), w.proj.uid.clone());
    let first = async move {
        let link = elsewhere.tracker.as_ref().unwrap();
        assert!(
            tracker_client::remove_board_column(link, &uid, &Viewer::public(), 0)
                .await
                .unwrap()
        );
    };
    let body = json!({ "name": "x" });
    let page = w.patch_losing(&mia, "board/columns/0", &body, first).await;
    assert_error(&page, StatusCode::CONFLICT, "edit_conflict", "columns");
    assert_eq!(w.columns().await, ["In progress", "To review", "Done"]);
}

/// Somebody else's repo answers as one that never was, for the same reads.
#[tokio::test]
async fn a_hidden_repo_answers_and_costs_what_a_missing_one_does() {
    let w = world(false).await;
    let dave = account(&w.ctx, "dave", None).await.uid;
    let own = group_of(&w.ctx, &dave, "own", None).await;
    for held in [
        SETTINGS,
        &[(Subject::Contents, Level::Read)],
        &[(Subject::Issues, Level::Read)],
    ] {
        let selection = Selection {
            repos: BTreeMap::new(),
            namespaces: [(own.uid.clone(), Permission::Maintainer)].into(),
        };
        let grant = ApiGrant {
            permissions: held.iter().copied().collect(),
            ..ApiGrant::default()
        };
        let made = pat::create_over(&w.ctx, &dave, "agent", selection, Some(grant), Lifetime::Default).await;
        let bearer = format!("Bearer {}", made.unwrap().unwrap().1);
        // Its first use is written down, which is no part of the comparison.
        w.get(&bearer, "tracker/settings").await;
        for (method, path, body) in [
            (Method::GET, "tracker/settings", Value::Null),
            (Method::PATCH, "tracker/settings", json!({ "labels": [] })),
            (Method::GET, "board/columns", Value::Null),
            (Method::POST, "board/columns", json!({ "name": "x" })),
            (Method::PATCH, "board/columns/0", json!({ "name": "x" })),
            (Method::DELETE, "board/columns/9", Value::Null),
        ] {
            let mut answers = Vec::new();
            for uid in [&w.proj.uid, &Uid::new()] {
                let dir = tempfile::tempdir().unwrap();
                let counted = Counted::over(&w.ctx, dir.path()).await;
                counted.reset();
                let uri = format!("{uid}/{path}");
                let page = call(&counted.ctx, method.clone(), &uri, &bearer, &body, &[]).await;
                assert_error(&page, StatusCode::NOT_FOUND, "not_found", path);
                answers.push((page.body, counted.reads().await));
            }
            assert_eq!(answers[0], answers[1], "{method} {path}");
        }
    }
}
