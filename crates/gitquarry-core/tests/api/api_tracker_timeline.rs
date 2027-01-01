//! `/_api/v1/repos/{uid}/issues/{number}/timeline` as a client sees it, through
//! `api::router` with a real `gitquarry-tracker` behind it: the gates, comments
//! and events merged in order, and the cursor across them.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::config::ApiSection;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::tracker_client;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Work, account, blank_board, git, send, serve_core_tracker_api, spawn_tracker};
use gitquarry_wire::tracker::{IssueEventKindDto, Viewer};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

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
        self.token_within(username, scopes, &[]).await
    }

    /// A token confined to `paths` of the repo; none leaves it whole.
    async fn token_within(&self, username: &str, scopes: &[ApiScope], paths: &[&str]) -> String {
        let (user, _) = gitquarry_core::auth::access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, username)
            .await
            .unwrap();
        let grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            paths: if paths.is_empty() {
                BTreeMap::new()
            } else {
                BTreeMap::from([(self.repo.clone(), paths.iter().map(ToString::to_string).collect())])
            },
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

impl Fixture {
    /// `number`'s `thread` (`comments` or `events`) and the names in it,
    /// oldest first.
    async fn thread(&self, number: u64, thread: &str) -> (s3db::Collection, Vec<String>) {
        let collection = s3db::Collection::new_owned(format!("repos/{}/issues/{number}/{thread}", self.repo));
        let names = collection.list_names(self.ctx.backend().as_ref()).await.unwrap();
        (collection, names)
    }

    /// Turns the oldest entry of a thread into one that still decrypts but
    /// can't be parsed, and answers its id.
    async fn damage(&self, number: u64, thread: &str) -> String {
        let (collection, mut names) = self.thread(number, thread).await;
        let (backend, name) = (self.ctx.backend(), names.remove(0));
        let (_, etag) = collection
            .get::<Value>(backend.as_ref(), &self.ctx.cipher, &name)
            .await
            .unwrap();
        let record = json!({ "created_at": 5 });
        let _ = collection
            .put(backend.as_ref(), &self.ctx.cipher, &name, &record, etag.as_deref())
            .await
            .unwrap();
        name
    }

    /// Overwrites the oldest entry of a thread with bytes no key opens.
    async fn garble(&self, number: u64, thread: &str) {
        let (collection, names) = self.thread(number, thread).await;
        let (backend, key) = (self.ctx.backend(), collection.key(&names[0]).unwrap());
        let (_sealed, etag) = backend.get(&key).await.unwrap();
        let _ = backend
            .put_cas(&key, b"not sealed".to_vec(), etag.as_deref())
            .await
            .unwrap();
    }

    /// An issue with two comments and two events, and its path.
    async fn busy_issue(&self, bearer: &str) -> (u64, String) {
        let number = self.file(bearer, "bug", "").await;
        let one = format!("/issues/{number}");
        for body in ["first", "second"] {
            self.post(&format!("{one}/comments"), bearer, json!({ "body": body }))
                .await;
            self.patch(&one, bearer, json!({ "title": body }), None).await;
        }
        (number, one)
    }
}

/// A damaged comment or event vanished from the thread as if nobody had ever
/// written it (#929).
#[test]
fn damaged_comments_and_events_are_counted_and_logged_beside_the_rest() {
    let logged = gitquarry_test_support::warnings(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let fx = fixture(true).await;
            let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
            let (number, one) = fx.busy_issue(&alice).await;
            let (comments, timeline) = (format!("{one}/comments"), format!("{one}/timeline"));
            for path in [&comments, &timeline] {
                assert_eq!(json(&fx.get(path, &alice).await)["unreadable"], 0, "{path}");
            }

            let damaged = fx.damage(number, "comments").await;
            let page = fx.get(&comments, &alice).await;
            assert_eq!(page.status, StatusCode::OK, "{}", page.body);
            let listed = json(&page);
            assert_eq!(listed["unreadable"], 1, "{listed}");
            assert_eq!(listed["items"].as_array().unwrap().len(), 1, "{listed}");
            assert_eq!(listed["items"][0]["body"], "second");

            fx.damage(number, "events").await;
            let page = fx.get(&timeline, &alice).await;
            assert_eq!(json(&page)["unreadable"], 2, "{}", page.body);
            assert_eq!(shape(&page), ["comment", "renamed"]);

            // Neither the edit nor its dry run may say that it isn't there.
            for query in ["", "?dry_run=true"] {
                let edit = json!({ "body": "new" });
                let page = fx
                    .patch(&format!("{comments}/{damaged}{query}"), &alice, edit, None)
                    .await;
                assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{query}: {}", page.body);
            }
        });
    });
    for record in ["comment of issue 1", "event of issue 1"] {
        assert!(logged.contains(record), "{record}: {logged}");
    }
}

/// Failing to decrypt means the wrong key or a swapped object, which leaving
/// the record out would hide.
#[tokio::test]
async fn a_comment_or_event_that_does_not_decrypt_fails_its_thread() {
    let fx = fixture(true).await;
    let alice = fx.token("alice", &[ApiScope::TrackerWrite]).await;
    for thread in ["comments", "events"] {
        let (number, one) = fx.busy_issue(&alice).await;
        fx.garble(number, thread).await;
        let page = fx.get(&format!("{one}/timeline"), &alice).await;
        assert!(page.status.is_server_error(), "{thread}: {} {}", page.status, page.body);
        let page = fx.get(&format!("{one}/comments"), &alice).await;
        assert_eq!(
            page.status.is_server_error(),
            thread == "comments",
            "{thread}: {}",
            page.body
        );
    }
}

impl Fixture {
    /// Waits for what core still sends the tracker in the background.
    async fn settle(&self) {
        let idle = async {
            while self.ctx.shutdown.in_flight().tasks > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), idle).await.unwrap();
    }

    async fn push_topic(&self) {
        let work = Work::new().await;
        work.commit(&[("a.txt", "one\n")], "base").await;
        git(work.path(), &["checkout", "-q", "-b", "topic"]).await;
        work.commit(&[("b.txt", "two\n")], "topic").await;
        let resolved = ResolvedRepo {
            uid: self.repo.clone(),
            remote: self.ctx.remote_for_uid(&self.repo),
        };
        work.push(&resolved, "refs/heads/main").await;
    }

    async fn open_merge(&self, bearer: &str, title: &str, description: &str) -> u64 {
        let merge = json!({
            "source_branch": "topic", "target_branch": "main", "title": title, "description": description,
        });
        let page = self.post("/merges", bearer, merge).await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        self.settle().await;
        json(&page)["number"].as_u64().unwrap()
    }

    async fn edit_merge(&self, bearer: &str, number: u64, edit: Value) {
        let page = self.patch(&format!("/merges/{number}"), bearer, edit, None).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        self.settle().await;
    }

    /// Actor and merge request of each reference on `issue`'s timeline.
    async fn references(&self, issue: u64, bearer: &str) -> Vec<(String, u64)> {
        let page = self.get(&format!("/issues/{issue}/timeline"), bearer).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        json(&page)["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["type"] == "referenced_by_merge_request")
            .map(|entry| {
                (
                    entry["actor"].as_str().unwrap().to_string(),
                    entry["number"].as_u64().unwrap(),
                )
            })
            .collect()
    }
}

const TRACKER_AND_REPO: &[ApiScope] = &[ApiScope::TrackerWrite, ApiScope::RepoWrite];

#[tokio::test]
async fn a_merge_request_shows_once_on_each_issue_it_mentions() {
    let fx = fixture(true).await;
    fx.push_topic().await;
    let alice = fx.token("alice", TRACKER_AND_REPO).await;
    let dave = fx.token("dave", TRACKER_AND_REPO).await;
    let (one, two) = (fx.file(&alice, "one", "").await, fx.file(&alice, "two", "").await);

    let mr = fx.open_merge(&dave, &format!("Fix #{one}"), "see #999, !2, x#2").await;
    let by = |actor: &str| vec![(actor.to_string(), mr)];
    assert_eq!(fx.references(one, &alice).await, by("dave"));
    assert!(fx.references(two, &alice).await.is_empty());

    // Changing something else isn't mentioning anything again.
    fx.edit_merge(&alice, mr, json!({ "assignees": ["dave"] })).await;
    fx.edit_merge(
        &alice,
        mr,
        json!({ "description": format!("closes #{one} and #{two}") }),
    )
    .await;
    assert_eq!(fx.references(one, &alice).await, by("dave"));
    assert_eq!(fx.references(two, &alice).await, by("alice"));

    // Nor is taking the mention out and putting it back.
    fx.edit_merge(&alice, mr, json!({ "title": "Fix", "description": "" }))
        .await;
    fx.edit_merge(&alice, mr, json!({ "description": format!("#{one} #{two}") }))
        .await;
    assert_eq!(fx.references(one, &alice).await, by("dave"));
    assert_eq!(fx.references(two, &alice).await, by("alice"));
}

#[tokio::test]
async fn a_dry_run_of_a_merge_request_leaves_no_reference() {
    let fx = fixture(true).await;
    fx.push_topic().await;
    let alice = fx.token("alice", TRACKER_AND_REPO).await;
    let issue = fx.file(&alice, "one", "").await;
    let merge = json!({
        "source_branch": "topic", "target_branch": "main", "title": format!("Fix #{issue}"), "description": "d",
    });
    let page = fx.post("/merges?dry_run=true", &alice, merge).await;
    assert!(page.status.is_success(), "{}", page.body);
    fx.settle().await;
    assert!(fx.references(issue, &alice).await.is_empty());
}

/// `tracker:*` scopes don't reach merge requests, and neither does a token
/// confined to some paths, so the timeline must not tell them of one.
#[tokio::test]
async fn a_token_that_cannot_read_merge_requests_is_not_told_of_one() {
    let fx = fixture(true).await;
    fx.push_topic().await;
    let alice = fx.token("alice", TRACKER_AND_REPO).await;
    let issue = fx.file(&alice, "one", "").await;
    let mr = fx.open_merge(&alice, &format!("Fix #{issue}"), "d").await;

    let reads_both = &[ApiScope::TrackerRead, ApiScope::RepoRead];
    let reader = fx.token("bob", reads_both).await;
    assert_eq!(fx.references(issue, &reader).await, [("alice".to_string(), mr)]);

    let tracker_only = fx.token("bob", &[ApiScope::TrackerRead]).await;
    let confined = fx.token_within("bob", reads_both, &["docs"]).await;
    for bearer in [&tracker_only, &confined] {
        let page = fx.get(&format!("/merges/{mr}"), bearer).await;
        assert!(page.status.is_client_error(), "{}", page.body);
        let page = fx.get(&format!("/issues/{issue}/timeline"), bearer).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert!(shape(&page).is_empty(), "{}", page.body);
    }
}

/// Closing an issue is the issue's history, so it stays, without the number.
#[tokio::test]
async fn a_token_that_cannot_read_merge_requests_gets_no_number_of_the_one_that_closed_an_issue() {
    let fx = fixture(true).await;
    fx.push_topic().await;
    let alice = fx
        .token(
            "alice",
            &[ApiScope::TrackerWrite, ApiScope::RepoWrite, ApiScope::RepoMerge],
        )
        .await;
    // An issue of another number, so that the two can't be mistaken.
    fx.file(&alice, "filler", "").await;
    let issue = fx.file(&alice, "one", "").await;
    let mr = fx.open_merge(&alice, "Fix it", &format!("closes #{issue}")).await;
    let page = fx.post(&format!("/merges/{mr}/merge"), &alice, json!({})).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    fx.settle().await;

    let one = format!("/issues/{issue}");
    let told = json(&fx.get(&one, &alice).await);
    assert_eq!(told["closed_by"], format!("!{mr}"));
    assert_eq!(told["close_reason"], json!({ "type": "merge_request", "number": mr }));
    let page = fx.get(&format!("{one}/timeline"), &alice).await;
    assert_eq!(shape(&page), ["referenced_by_merge_request", "closed_by_merge_request"]);
    assert_eq!(json(&page)["items"][1]["number"], mr);

    let both = &[ApiScope::TrackerWrite, ApiScope::RepoRead];
    let tracker_only = fx.token("dave", &[ApiScope::TrackerWrite]).await;
    let confined = fx.token_within("dave", both, &["docs"]).await;
    for bearer in [&tracker_only, &confined] {
        let page = fx.get(&format!("{one}/timeline"), bearer).await;
        let kinds = shape(&page);
        assert_eq!(kinds[0], "closed_by_merge_request", "{kinds:?}");
        assert!(!kinds.contains(&"referenced_by_merge_request".to_string()), "{kinds:?}");
        let entry = &json(&page)["items"][0];
        assert!(entry.get("number").is_none(), "{entry}");
        assert_eq!(entry["actor"], "alice");

        let listed = json(&fx.get("/issues?status=closed", bearer).await)["items"][0].clone();
        let viewed = json(&fx.get(&one, bearer).await);
        let edited = json(&fx.patch(&one, bearer, json!({ "title": "two" }), None).await);
        let operations = json!({ "operations": [{ "op": "edit", "number": issue, "title": "three" }] });
        let batch = json(&fx.post("/issues/batch", bearer, operations).await)["results"][0]["body"].clone();
        let reopen = format!("{one}/reopen?dry_run=true");
        let preview = json(&fx.post(&reopen, bearer, json!({})).await);
        assert_eq!(preview["status"], "open", "{preview}");
        assert!(
            preview["closed_by"].is_null() && preview["close_reason"].is_null(),
            "{preview}"
        );
        for answer in [listed, viewed, edited, batch] {
            assert_eq!(answer["number"], issue, "{answer}");
            assert_eq!(answer["status"], "closed", "{answer}");
            assert!(answer["closed_by"].is_null(), "{answer}");
            assert!(answer["closed_at"].is_string(), "{answer}");
            assert_eq!(answer["close_reason"], json!({ "type": "merge_request" }), "{answer}");
        }
    }

    // An issue closed before reasons were recorded has only `closed_by`.
    let issues = s3db::Collection::new_owned(format!("repos/{}/issues", fx.repo));
    let (backend, name) = (fx.ctx.backend(), issue.to_string());
    let (record, etag) = issues
        .get::<Value>(backend.as_ref(), &fx.ctx.cipher, &name)
        .await
        .unwrap();
    let mut record = record.unwrap();
    record.as_object_mut().unwrap().remove("close_reason").unwrap();
    let _ = issues
        .put(backend.as_ref(), &fx.ctx.cipher, &name, &record, etag.as_deref())
        .await
        .unwrap();
    assert_eq!(json(&fx.get(&one, &alice).await)["closed_by"], format!("!{mr}"));
    let old = json(&fx.get(&one, &tracker_only).await);
    assert!(old["closed_by"].is_null() && old["close_reason"].is_null(), "{old}");
}

/// The card stays, since `position` counts it.
#[tokio::test]
async fn a_token_that_cannot_read_merge_requests_gets_no_number_on_their_cards() {
    let fx = fixture(true).await;
    fx.push_topic().await;
    let link = fx.ctx.tracker.as_ref().unwrap();
    blank_board(&fx.ctx, &fx.repo).await;
    for column in ["Todo", "Doing"] {
        assert!(
            tracker_client::add_board_column(link, &fx.repo, &Viewer::public(), column)
                .await
                .unwrap()
        );
    }
    let alice = fx.token("alice", TRACKER_AND_REPO).await;
    let issue = fx.file(&alice, "one", "").await;
    let mr = fx.open_merge(&alice, "Fix it", "d").await;
    for card in [
        json!({ "type": "merge_request", "number": mr }),
        json!({ "type": "issue", "number": issue }),
    ] {
        let page = fx.post("/board/columns/0/cards", &alice, card).await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    }
    let told = json(&fx.get("/board", &alice).await);
    assert_eq!(told["columns"][0]["cards"][0]["number"], mr);
    let id = &told["columns"][0]["cards"][0]["id"];

    let both = &[ApiScope::TrackerWrite, ApiScope::RepoRead];
    let tracker_only = fx.token("dave", &[ApiScope::TrackerWrite]).await;
    let confined = fx.token_within("dave", both, &["docs"]).await;
    for bearer in [&tracker_only, &confined] {
        let cards = json(&fx.get("/board", bearer).await)["columns"][0]["cards"].clone();
        assert_eq!(cards[0], json!({ "id": id, "type": "merge_request" }));
        assert_eq!(cards[1]["number"], issue);
        for query in ["?dry_run=true", ""] {
            let to = json!({ "column": 0, "position": 0 });
            let page = fx.post(&format!("/board/cards/{id}/move{query}"), bearer, to).await;
            assert_eq!(page.status, StatusCode::OK, "{}", page.body);
            assert_eq!(json(&page)["columns"][0]["cards"], cards, "{query}");
        }
    }
}

/// One event of each kind the tracker can send, from a list the compiler
/// refuses while a kind is missing from it.
macro_rules! gq_event_of_each_kind {
    ($($kind:ident { $($field:ident: $value:expr),* })*) => {{
        let _complete = |kind: &IssueEventKindDto| match kind {
            $(IssueEventKindDto::$kind { .. } => (),)*
        };
        [$(IssueEventKindDto::$kind { $($field: $value),* }),*]
    }};
}

#[tokio::test]
async fn the_openapi_document_names_every_kind_of_event() {
    let text = String::new;
    let events = gq_event_of_each_kind! {
        Renamed { from: text(), to: text() }
        Labeled { label: text() }
        Unlabeled { label: text() }
        Assigned { user: text() }
        Unassigned { user: text() }
        MilestoneChanged { from: None, to: None }
        PriorityChanged { from: None, to: None }
        KindChanged { from: None, to: None }
        EstimateChanged { from: None, to: None }
        TimeEstimateChanged { from: None, to: None }
        Closed { state: text() }
        ClosedByMergeRequest { number: 1 }
        ReferencedByMergeRequest { number: 1 }
        Reopened { state: text() }
        StateChanged { from: text(), to: text() }
        ParentChanged { from: None, to: None }
        BlocksAdded { issue: 1 }
        BlocksRemoved { issue: 1 }
        BlockedByAdded { issue: 1 }
        BlockedByRemoved { issue: 1 }
        RelatedAdded { issue: 1 }
        RelatedRemoved { issue: 1 }
        MergeRequestLinked { number: 1, closes: true }
        MergeRequestUnlinked { number: 1 }
        Locked {}
        Unlocked {}
        Pinned {}
        Unpinned {}
        MadeConfidential {}
        MadePublic {}
        Unknown {}
    };
    let mut emitted: Vec<Value> = events
        .iter()
        .map(|event| serde_json::to_value(event).unwrap()["type"].clone())
        .collect();

    let fx = fixture(false).await;
    let app = axum::Router::new()
        .merge(api::router(&fx.ctx))
        .with_state(Arc::clone(&fx.ctx));
    let bearer = fx.token("alice", &[ApiScope::TrackerRead]).await;
    let request = Request::get("/_api/v1/openapi.json")
        .header(header::HOST, "gq.example")
        .header(header::AUTHORIZATION, bearer);
    let document = json(&send(&app, request.body(Body::empty()).unwrap()).await);
    let named = &document["components"]["schemas"]["IssueTimelineEntry"]["properties"]["type"]["enum"];
    let mut named = named.as_array().unwrap().clone();
    named.sort_by_key(Value::to_string);
    emitted.sort_by_key(Value::to_string);
    assert_eq!(named, emitted);
}

/// The tracker refuses a number that names no merge request, or one already
/// on the board, so any answer that depends on the number tells which exist.
#[tokio::test]
async fn a_token_that_cannot_read_merge_requests_cannot_probe_them_through_the_board() {
    let fx = fixture(true).await;
    fx.push_topic().await;
    let link = fx.ctx.tracker.as_ref().unwrap();
    blank_board(&fx.ctx, &fx.repo).await;
    assert!(
        tracker_client::add_board_column(link, &fx.repo, &Viewer::public(), "Todo")
            .await
            .unwrap()
    );
    let alice = fx.token("alice", TRACKER_AND_REPO).await;
    let mr = fx.open_merge(&alice, "Fix it", "d").await;
    let card = |number: u64| json!({ "type": "merge_request", "number": number });

    let both = &[ApiScope::TrackerWrite, ApiScope::RepoRead];
    let tracker_only = fx.token("dave", &[ApiScope::TrackerWrite]).await;
    let confined = fx.token_within("dave", both, &["docs"]).await;
    let mut answers = Vec::new();
    for on_board in [false, true] {
        if on_board {
            let page = fx.post("/board/columns/0/cards", &alice, card(mr)).await;
            assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        }
        let before = json(&fx.get("/board", &alice).await);
        for bearer in [&tracker_only, &confined] {
            for path in ["/board/columns/0/cards", "/board/columns/9/cards"] {
                for query in ["", "?dry_run=true"] {
                    for number in [mr, 999, 0] {
                        let page = fx.post(&format!("{path}{query}"), bearer, card(number)).await;
                        assert_eq!(
                            page.status,
                            StatusCode::FORBIDDEN,
                            "{path}{query} !{number}: {}",
                            page.body
                        );
                        let body = json(&page);
                        answers.push((body["code"].clone(), body["message"].clone(), body["hint"].clone()));
                    }
                }
            }
        }
        assert_eq!(json(&fx.get("/board", &alice).await)["columns"], before["columns"]);
    }
    assert_eq!(answers[0].0, "forbidden");
    assert!(answers.iter().all(|answer| *answer == answers[0]), "{answers:?}");

    let whole = fx.token("dave", both).await;
    let page = fx.post("/board/columns/0/cards", &whole, card(999)).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    let id = json(&fx.get("/board", &alice).await)["columns"][0]["cards"][0]["id"].clone();
    let page = fx
        .call(
            Method::DELETE,
            &format!("/board/cards/{id}"),
            Some(&tracker_only),
            None,
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = fx.post("/board/columns/0/cards", &whole, card(mr)).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
}
