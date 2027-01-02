//! `/_api/v1/repos/{uid}/merges/{number}/issues` and
//! `/_api/v1/repos/{uid}/issues/{number}/merges` as a client sees them, with a
//! real `gitquarry-tracker` behind: who may read and edit the links, when, and
//! which issues a merge closes for them.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::limits::ApiLimits;
use gitquarry_core::app::{AppContext, ResolvedRepo, TrackerLink};
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::auth::token_permissions::{Level, Subject};
use gitquarry_core::config::ApiSection;
use gitquarry_core::domain;
use gitquarry_core::migrations::{CONFIDENTIAL_READER_FLOOR, raise_reader_floor};
use gitquarry_core::storage::Cas;
use gitquarry_core::storage::entities::{CloseIssuesOn, Visibility};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Work, account, git, send, serve_core_tracker_api, spawn_tracker};
use gitquarry_tracker::storage::issues::{get_issue_unfiltered, put_issue};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

const BOTH: &[ApiScope] = &[ApiScope::TrackerWrite, ApiScope::RepoWrite, ApiScope::RepoMerge];

/// `alice`'s private `alice/proj`, where `dave` is a developer, `bob` and
/// `carol` reporters. `topic` and `later` are each a commit ahead of `main`,
/// the default branch, and `release` is where it was.
struct Fixture {
    _dir: tempfile::TempDir,
    _work: Work,
    ctx: Arc<AppContext>,
    repo: ResolvedRepo,
}

enum Tracker {
    Up,
    Down,
    Absent,
}

async fn fixture(tracker: Tracker) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let section = ApiSection {
        requests_per_minute: 1200,
        ..ApiSection::default()
    };
    let base = AppContext {
        api_limits: ApiLimits::new(&section),
        ..gitquarry_test_support::ctx(dir.path())
    };
    let (link, port) = match tracker {
        Tracker::Up => {
            let (_, link, port) = spawn_tracker(&base).await;
            (Some(link), Some(port))
        }
        Tracker::Down => {
            let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let link = TrackerLink {
                base_url: format!("http://{}", gone.local_addr().unwrap()),
                internal_token: "unused".to_string(),
                http: reqwest::Client::new(),
            };
            (Some(link), None)
        }
        Tracker::Absent => (None, None),
    };
    let ctx = Arc::new(AppContext { tracker: link, ..base });
    if let Some(port) = port {
        serve_core_tracker_api(Arc::clone(&ctx), port).await;
    }
    for user in ["alice", "bob", "carol", "dave", "eve"] {
        account(&ctx, user, None).await;
    }
    let repo = domain::repo::create(&ctx, "alice/proj", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    for (user, permission) in [
        ("bob", Permission::Reporter),
        ("carol", Permission::Reporter),
        ("dave", Permission::Developer),
    ] {
        let _ = domain::repo::set_permission(&ctx, &repo.uid, user, Some(permission), Locale::En)
            .await
            .unwrap();
    }
    let work = Work::new().await;
    work.commit(&[("a.txt", "one\n")], "base").await;
    git(work.path(), &["branch", "release"]).await;
    for branch in ["topic", "later"] {
        git(work.path(), &["checkout", "-q", "-b", branch, "release"]).await;
        work.commit(&[(branch, "two\n")], branch).await;
    }
    work.push(&repo, "refs/heads/main").await;
    Fixture {
        _dir: dir,
        _work: work,
        ctx,
        repo,
    }
}

fn json(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap_or_else(|e| panic!("{e}: {}", page.body))
}

fn code(page: &Page) -> String {
    json(page)["code"].as_str().unwrap().to_string()
}

impl Fixture {
    async fn token(&self, username: &str, scopes: &[ApiScope]) -> String {
        self.token_within(username, scopes, Permission::Owner, &[]).await
    }

    /// Confined to `paths` of the repo; none leaves it whole.
    async fn token_within(&self, username: &str, scopes: &[ApiScope], ceiling: Permission, paths: &[&str]) -> String {
        let (user, _) = gitquarry_core::auth::access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, username)
            .await
            .unwrap();
        let uid = &self.repo.uid;
        let grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            paths: if paths.is_empty() {
                BTreeMap::new()
            } else {
                BTreeMap::from([(uid.clone(), paths.iter().map(ToString::to_string).collect())])
            },
            ..ApiGrant::default()
        };
        let repos = BTreeMap::from([(uid.clone(), ceiling)]);
        let secret = pat::create_api(&self.ctx, &user.unwrap().uid, "agent", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap()
            .1;
        format!("Bearer {secret}")
    }

    async fn call(&self, method: Method, path: &str, bearer: &str, body: Option<Value>) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let request = Request::builder()
            .method(method)
            .uri(format!("/_api/v1/repos/{}{path}", self.repo.uid))
            .header(header::HOST, "gq.example")
            .header(header::AUTHORIZATION, bearer)
            .header(header::CONTENT_TYPE, "application/json");
        let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
        send(&app, request.body(body).unwrap()).await
    }

    async fn get(&self, path: &str, bearer: &str) -> Page {
        self.call(Method::GET, path, bearer, None).await
    }

    async fn post(&self, path: &str, bearer: &str, body: Value) -> Page {
        self.call(Method::POST, path, bearer, Some(body)).await
    }

    /// [`Self::post`], and what it answers.
    async fn posted(&self, path: &str, bearer: &str, body: Value) -> Value {
        let page = self.post(path, bearer, body).await;
        assert!(page.status.is_success(), "{path}: {} {}", page.status, page.body);
        self.settle().await;
        json(&page)
    }

    async fn read(&self, path: &str, bearer: &str) -> Value {
        let page = self.get(path, bearer).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        json(&page)
    }

    /// Waits for what core still sends the tracker in the background.
    async fn settle(&self) {
        let idle = async {
            while self.ctx.shutdown.in_flight().tasks > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), idle).await.unwrap();
    }

    async fn file(&self, bearer: &str, title: &str) -> u64 {
        let issue = self.posted("/issues", bearer, json!({ "title": title })).await;
        issue["number"].as_u64().unwrap()
    }

    async fn open(&self, bearer: &str, branches: (&str, &str), description: &str) -> u64 {
        let (source, target) = branches;
        let new = json!({
            "source_branch": source, "target_branch": target, "title": "Work", "description": description,
        });
        self.posted("/merges", bearer, new).await["number"].as_u64().unwrap()
    }

    async fn status(&self, issue: u64, bearer: &str) -> String {
        let issue = self.read(&format!("/issues/{issue}"), bearer).await;
        issue["status"].as_str().unwrap().to_string()
    }
}

#[tokio::test]
async fn both_sides_show_a_link_and_whether_it_closes() {
    let fx = fixture(Tracker::Up).await;
    let alice = fx.token("alice", BOTH).await;
    let filler = fx.file(&alice, "filler").await;
    let (linked, named) = (fx.file(&alice, "linked").await, fx.file(&alice, "named").await);
    let mr = fx.open(&alice, ("topic", "main"), &format!("closes #{named}")).await;
    let issues = format!("/merges/{mr}/issues");

    let add = json!({ "add": [{ "number": linked }, { "number": filler, "closes": false }] });
    let dry = fx.posted(&format!("{issues}?dry_run=true"), &alice, add.clone()).await;
    assert_eq!(dry["items"].as_array().unwrap().len(), 3, "{dry}");
    let before = fx.read(&issues, &alice).await;
    assert_eq!(before["items"].as_array().unwrap().len(), 1, "{before}");

    let after = fx.posted(&issues, &alice, add).await;
    assert_eq!(after, fx.read(&issues, &alice).await);
    assert_eq!(after, dry);
    assert_eq!(after["target_branch_closes"], true);
    assert_eq!(after["will_close"], json!([linked, named]));
    assert_eq!(after["partial"], false);
    assert_eq!(after["unreadable"], 0);
    assert_eq!(
        after["items"][1],
        json!({
            "number": linked, "title": "linked", "status": "open", "kind": null, "linked": true,
            "by_keyword": false, "closes": true, "blocked": false, "open_children": 0, "confidential": false,
        })
    );
    assert_eq!(after["items"][0]["closes"], false);
    assert_eq!(after["items"][2]["linked"], false);
    assert_eq!(after["items"][2]["by_keyword"], true);

    let merges = fx.read(&format!("/issues/{linked}/merges"), &alice).await;
    assert_eq!(
        merges,
        json!({ "items": [{ "number": mr, "title": "Work", "status": "open", "closes": true }], "unreadable": 0 })
    );
    let merges = fx.read(&format!("/issues/{named}/merges"), &alice).await;
    assert_eq!(merges["items"], json!([]));

    let gone = fx.posted(&issues, &alice, json!({ "remove": [linked, filler] })).await;
    assert_eq!(gone["will_close"], json!([named]));
    let merges = fx.read(&format!("/issues/{linked}/merges"), &alice).await;
    assert_eq!(merges["items"], json!([]));
}

#[tokio::test]
async fn a_merge_request_names_a_confidential_issue_only_to_a_token_that_may_see_it() {
    let fx = fixture(Tracker::Up).await;
    let alice = fx.token("alice", BOTH).await;
    let (backend, cipher) = (fx.ctx.backend(), &fx.ctx.cipher);
    let issue = fx.file(&alice, "hidden").await;
    let mr = fx.open(&alice, ("topic", "main"), "").await;
    let issues = format!("/merges/{mr}/issues");
    fx.posted(&issues, &alice, json!({ "add": [{ "number": issue }] }))
        .await;
    raise_reader_floor(backend.as_ref(), cipher, CONFIDENTIAL_READER_FLOOR)
        .await
        .unwrap();
    let (stored, etag) = get_issue_unfiltered(backend.as_ref(), cipher, &fx.repo.uid, issue)
        .await
        .unwrap();
    let mut stored = stored.unwrap();
    stored.confidential = true;
    let put = put_issue(backend.as_ref(), cipher, &fx.repo.uid, &stored, etag.as_deref()).await;
    assert_eq!(put.unwrap(), Cas::Ok);

    let owner = gitquarry_core::auth::access::get_user(backend.as_ref(), cipher, "alice").await;
    let grant = ApiGrant {
        permissions: BTreeMap::from([
            (Subject::Contents, Level::Read),
            (Subject::MergeRequests, Level::Write),
            (Subject::Issues, Level::Write),
            (Subject::ConfidentialIssues, Level::Write),
        ]),
        ..ApiGrant::default()
    };
    let repos = BTreeMap::from([(fx.repo.uid.clone(), Permission::Owner)]);
    let owner = owner.unwrap().0.unwrap().uid;
    let made = pat::create_api(&fx.ctx, &owner, "trusted", repos, grant, Lifetime::Default).await;
    let trusted = format!("Bearer {}", made.unwrap().unwrap().1);

    assert_eq!(fx.read(&issues, &alice).await["items"], json!([]));
    let named = fx.read(&issues, &trusted).await;
    assert_eq!(named["items"][0]["number"], issue);
    assert_eq!(named["items"][0]["confidential"], true, "{named}");
    let kept = fx.posted(&issues, &trusted, json!({})).await;
    assert_eq!(kept["items"][0]["number"], issue, "{kept}");
}

#[tokio::test]
async fn a_merge_closes_what_the_links_say_and_freezes_them() {
    let fx = fixture(Tracker::Up).await;
    let alice = fx.token("alice", BOTH).await;
    let ticked = fx.file(&alice, "ticked").await;
    let vetoed = fx.file(&alice, "vetoed").await;
    let named = fx.file(&alice, "named").await;
    let text = format!("closes #{vetoed} and closes #{named}");
    let mr = fx.open(&alice, ("topic", "main"), &text).await;
    let issues = format!("/merges/{mr}/issues");
    let add = json!({ "add": [{ "number": ticked, "closes": true }, { "number": vetoed, "closes": false }] });
    let shown = fx.posted(&issues, &alice, add).await;
    assert_eq!(shown["will_close"], json!([ticked, named]));

    fx.posted(&format!("/merges/{mr}/merge"), &alice, json!({})).await;
    assert_eq!(fx.status(ticked, &alice).await, "closed");
    assert_eq!(fx.status(named, &alice).await, "closed");
    assert_eq!(fx.status(vetoed, &alice).await, "open");

    let after = fx.read(&issues, &alice).await;
    assert_eq!(after["will_close"], json!([]));
    assert_eq!(after["items"].as_array().unwrap().len(), 3);
    for query in ["", "?dry_run=true"] {
        let edit = json!({ "remove": [ticked] });
        let page = fx.post(&format!("{issues}{query}"), &alice, edit).await;
        assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
        assert_eq!(code(&page), "invalid_state");
    }
    let merges = fx.read(&format!("/issues/{ticked}/merges"), &alice).await;
    assert_eq!(merges["items"][0]["status"], "merged");
}

/// Explicit links are held to the repo's `close_issues_on` as keywords are.
#[tokio::test]
async fn a_link_closes_nothing_from_a_branch_that_closes_no_issues() {
    let fx = fixture(Tracker::Up).await;
    let alice = fx.token("alice", BOTH).await;
    let issue = fx.file(&alice, "one").await;
    let add = json!({ "add": [{ "number": issue, "closes": true }] });
    for (source, setting, closes) in [
        ("topic", CloseIssuesOn::DefaultBranch, false),
        ("later", CloseIssuesOn::AnyBranch, true),
    ] {
        let cas = domain::repo::set_close_issues_on(&fx.ctx, &fx.repo, setting)
            .await
            .unwrap();
        assert_eq!(cas, Cas::Ok);
        let mr = fx.open(&alice, (source, "release"), "").await;
        let shown = fx.posted(&format!("/merges/{mr}/issues"), &alice, add.clone()).await;
        assert_eq!(shown["target_branch_closes"], closes, "{shown}");
        assert_eq!(shown["items"][0]["closes"], true);
        assert_eq!(shown["will_close"], if closes { json!([issue]) } else { json!([]) });
        fx.posted(&format!("/merges/{mr}/merge"), &alice, json!({})).await;
        let status = if closes { "closed" } else { "open" };
        assert_eq!(fx.status(issue, &alice).await, status);
    }
}

#[tokio::test]
async fn closing_the_merge_request_closes_no_issue_and_keeps_its_links() {
    let fx = fixture(Tracker::Up).await;
    let alice = fx.token("alice", BOTH).await;
    let issue = fx.file(&alice, "one").await;
    let mr = fx.open(&alice, ("topic", "main"), "").await;
    let issues = format!("/merges/{mr}/issues");
    fx.posted(&issues, &alice, json!({ "add": [{ "number": issue }] }))
        .await;
    fx.posted(&format!("/merges/{mr}/close"), &alice, json!({})).await;
    assert_eq!(fx.status(issue, &alice).await, "open");
    let shown = fx.read(&issues, &alice).await;
    assert_eq!(shown["items"][0]["linked"], true);
    assert_eq!(shown["will_close"], json!([]));
}

#[tokio::test]
async fn only_the_author_or_a_developer_edits_the_links() {
    let fx = fixture(Tracker::Up).await;
    let alice = fx.token("alice", BOTH).await;
    let issue = fx.file(&alice, "one").await;
    let bob = fx.token("bob", BOTH).await;
    let mr = fx.open(&bob, ("topic", "main"), "").await;
    let issues = format!("/merges/{mr}/issues");
    let add = json!({ "add": [{ "number": issue }] });

    // The author, a reporter.
    fx.posted(&issues, &bob, add.clone()).await;
    let dave = fx.token("dave", BOTH).await;
    fx.posted(&issues, &dave, json!({ "add": [{ "number": issue, "closes": false }] }))
        .await;

    let carol = fx.token("carol", BOTH).await;
    let page = fx.post(&issues, &carol, json!({ "remove": [issue] })).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    let shown = fx.read(&issues, &carol).await;
    assert_eq!(shown["items"][0]["closes"], false);

    let eve = fx.token("eve", BOTH).await;
    for page in [fx.get(&issues, &eve).await, fx.post(&issues, &eve, add.clone()).await] {
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
    }
    for path in ["/merges/99/issues", "/merges/041/issues"] {
        for page in [fx.get(path, &alice).await, fx.post(path, &alice, add.clone()).await] {
            assert_eq!(page.status, StatusCode::NOT_FOUND, "{path}: {}", page.body);
        }
    }

    gitquarry_test_support::set_archived(&fx.ctx, &fx.repo, true).await;
    let page = fx.post(&issues, &alice, json!({ "remove": [issue] })).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(fx.read(&issues, &alice).await["items"][0]["linked"], true);
}

/// A token needs its scope of each half, and one that can't read merge
/// requests isn't told that an issue has any.
#[tokio::test]
async fn a_token_needs_both_scopes() {
    use ApiScope::{RepoRead, RepoWrite, TrackerRead, TrackerWrite};
    let fx = fixture(Tracker::Up).await;
    let alice = fx.token("alice", BOTH).await;
    fx.file(&alice, "filler").await;
    let issue = fx.file(&alice, "one").await;
    let mr = fx.open(&alice, ("topic", "main"), "").await;
    let issues = format!("/merges/{mr}/issues");
    let edit = json!({ "add": [{ "number": issue }] });
    fx.posted(&issues, &alice, edit.clone()).await;

    let reads = fx.token("alice", &[RepoRead, TrackerRead]).await;
    fx.read(&issues, &reads).await;
    fx.read(&format!("/issues/{issue}/merges"), &reads).await;
    let whole = Permission::Owner;
    for (bearer, may_read) in [
        (reads, true),
        (fx.token("alice", &[RepoWrite, TrackerRead]).await, true),
        (fx.token("alice", &[RepoRead, TrackerWrite]).await, true),
        (fx.token("alice", &[RepoWrite]).await, false),
        (fx.token("alice", &[TrackerWrite]).await, false),
        (fx.token_within("alice", BOTH, whole, &["docs"]).await, false),
        (fx.token_within("alice", BOTH, Permission::Reporter, &[]).await, true),
    ] {
        let page = fx.post(&issues, &bearer, edit.clone()).await;
        assert!(page.status.is_client_error(), "{} {}", page.status, page.body);
        let page = fx.get(&issues, &bearer).await;
        assert_eq!(page.status.is_success(), may_read, "{}", page.body);
        let page = fx.get(&format!("/issues/{issue}/merges"), &bearer).await;
        assert_eq!(page.status.is_success(), may_read, "{}", page.body);
    }

    let types = async |bearer: &str| -> Vec<Value> {
        let page = fx.read(&format!("/issues/{issue}/timeline"), bearer).await;
        let items = page["items"].as_array().unwrap();
        items.iter().map(|entry| entry["type"].clone()).collect()
    };
    fx.posted(&issues, &alice, json!({ "remove": [issue] })).await;
    assert_eq!(types(&alice).await, ["merge_request_linked", "merge_request_unlinked"]);
    let tracker_only = fx.token("alice", &[TrackerRead]).await;
    assert!(types(&tracker_only).await.is_empty());
}

#[tokio::test]
async fn a_bad_edit_changes_nothing() {
    let fx = fixture(Tracker::Up).await;
    let alice = fx.token("alice", BOTH).await;
    let issue = fx.file(&alice, "one").await;
    let mr = fx.open(&alice, ("topic", "main"), "").await;
    let issues = format!("/merges/{mr}/issues");
    for body in [
        json!({ "add": [{ "number": issue }, { "number": 99 }] }),
        json!({ "add": [{ "number": issue }], "remove": [issue] }),
        json!({ "add": [{ "number": issue, "close": true }] }),
        json!({ "link": [issue] }),
    ] {
        let page = fx.post(&issues, &alice, body).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    }
    assert_eq!(fx.read(&issues, &alice).await["items"], json!([]));
}

/// The merge itself never waits for the tracker, up or not.
#[tokio::test]
async fn without_a_tracker_the_links_are_unavailable_and_the_merge_lands() {
    for tracker in [Tracker::Down, Tracker::Absent] {
        let fx = fixture(tracker).await;
        let alice = fx.token("alice", BOTH).await;
        let mr = fx.open(&alice, ("topic", "main"), "closes #1").await;
        let issues = format!("/merges/{mr}/issues");
        for page in [
            fx.get(&issues, &alice).await,
            fx.post(&issues, &alice, json!({ "add": [{ "number": 1 }] })).await,
            fx.get("/issues/1/merges", &alice).await,
        ] {
            assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{}", page.body);
            assert_eq!(code(&page), "tracker_unavailable");
        }
        fx.posted(&format!("/merges/{mr}/merge"), &alice, json!({})).await;
        let merged = fx.read(&format!("/merges/{mr}"), &alice).await;
        assert_eq!(merged["status"], "merged");
    }
}
