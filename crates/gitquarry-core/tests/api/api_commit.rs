//! `POST /_api/v1/repos/{uid}/commits` as a client sees it, through
//! `api::router`, over a real history pushed into a repo: commits on a
//! feature branch, the default and protected branches refused, a stale
//! base, unsafe paths, a new branch, the size caps, a token confined to
//! paths, dry runs and replays, and what the commit leaves behind.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::idempotency;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::events::RepoEvent;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::interrupted::{Before, Interrupted};
use gitquarry_test_support::{Page, Work, account, git, send};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const WRITE: &[ApiScope] = &[ApiScope::RepoRead, ApiScope::RepoWrite];
const COMMITS: &str = "/_api/v1/repos/:uid/commits";

struct Fixture {
    ctx: Arc<AppContext>,
    repo: Uid,
    resolved: ResolvedRepo,
    work: Work,
}

/// `alice/proj` with `main` (the default branch), `feature` and the
/// protected `release`, all at one commit holding `README.md`,
/// `src/lib.rs` and `src/old.rs`. `bob` is a developer on it, `carol` a
/// reporter.
async fn fixture(dir: &Path) -> Fixture {
    let ctx = Arc::new(gitquarry_test_support::ctx(dir));
    account(&ctx, "alice", None).await;
    account(&ctx, "bob", Some("bob@example.com")).await;
    account(&ctx, "carol", None).await;
    let resolved = gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    for (user, permission) in [("bob", Permission::Developer), ("carol", Permission::Reporter)] {
        let _ = gitquarry_core::domain::repo::set_permission(&ctx, &resolved.uid, user, Some(permission), Locale::En)
            .await
            .unwrap();
    }
    let work = Work::new().await;
    work.commit(
        &[
            ("README.md", "# proj\n"),
            ("src/lib.rs", "pub fn a() {}\n"),
            ("src/old.rs", "pub fn old() {}\n"),
        ],
        "base",
    )
    .await;
    git(work.path(), &["branch", "feature"]).await;
    git(work.path(), &["branch", "release"]).await;
    work.push(&resolved, "refs/heads/main").await;
    let _ = gitquarry_core::domain::repo::set_protected_branches(&ctx, &resolved, "release", Locale::En)
        .await
        .unwrap();
    Fixture {
        repo: resolved.uid.clone(),
        ctx,
        resolved,
        work,
    }
}

impl Fixture {
    async fn token_for(&self, username: &str, scopes: &[ApiScope], grant_paths: &[&str]) -> String {
        let (user, _) = gitquarry_core::auth::access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, username)
            .await
            .unwrap();
        let mut grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            paths: BTreeMap::new(),
        };
        if !grant_paths.is_empty() {
            let paths = grant_paths.iter().map(|p| p.to_string()).collect::<BTreeSet<_>>();
            grant.paths.insert(self.repo.clone(), paths);
        }
        let repos = BTreeMap::from([(self.repo.clone(), Permission::Owner)]);
        let secret = gitquarry_core::auth::domain::pat::create_api(
            &self.ctx,
            &user.unwrap().uid,
            "agent",
            repos,
            grant,
            Lifetime::Default,
        )
        .await
        .unwrap()
        .unwrap()
        .1;
        format!("Bearer {secret}")
    }

    async fn token(&self, username: &str) -> String {
        self.token_for(username, WRITE, &[]).await
    }

    /// `uri` with `:uid` standing for the fixture's repo.
    async fn request(&self, method: Method, uri: &str, bearer: &str, body: Option<String>, key: Option<&str>) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let uri = uri.replace(":uid", self.repo.as_str());
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "gq.example:8080")
            .header(header::AUTHORIZATION, bearer);
        if let Some(key) = key {
            request = request.header(idempotency::HEADER, key);
        }
        send(&app, request.body(body.map_or_else(Body::empty, Body::from)).unwrap()).await
    }

    async fn commit(&self, bearer: &str, body: Value) -> Page {
        self.request(Method::POST, COMMITS, bearer, Some(body.to_string()), None)
            .await
    }

    async fn get(&self, uri: &str, bearer: &str) -> Value {
        let page = self.request(Method::GET, uri, bearer, None, None).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        json(&page)
    }

    async fn branch(&self, name: &str) -> Option<String> {
        let (manifest, _) = self.resolved.remote.get_manifest().await.unwrap();
        manifest.refs.get(&format!("refs/heads/{name}")).cloned()
    }

    /// `git args` in the repo's mirror, synced to the bucket.
    async fn mirror_git(&self, args: &[&str]) -> String {
        let mirror = self.ctx.open_mirror(&self.resolved).await.unwrap();
        let mut full = vec!["--git-dir", mirror.path.to_str().unwrap()];
        full.extend_from_slice(args);
        git(&mirror.path, &full).await
    }
}

fn json(page: &Page) -> Value {
    serde_json::from_str(&page.body).unwrap_or_else(|e| panic!("{e}: {}", page.body))
}

fn code(page: &Page) -> String {
    json(page)["code"].as_str().unwrap_or_default().to_string()
}

fn put(path: &str, content: &str) -> Value {
    json!({"op": "put", "path": path, "content": content})
}

fn body(branch: &str, base: &str, changes: Value) -> Value {
    json!({"branch": branch, "base_sha": base, "message": "Change things", "changes": changes})
}

#[tokio::test]
async fn a_developer_commits_put_delete_and_move_to_a_feature_branch() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob").await;
    let base = fx.branch("feature").await.unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    fx.ctx.events.register(Arc::new(move |event| {
        let _ = tx.lock().unwrap().send(event);
    }));

    let page = fx
        .commit(
            &bob,
            body(
                "feature",
                &base,
                json!([
                    put("docs/new.md", "hello\n"),
                    {"op": "put", "path": "bin/run.sh", "content_base64": "IyEvYmluL3NoCg==", "executable": true},
                    {"op": "delete", "path": "README.md"},
                    {"op": "move", "from": "src/old.rs", "path": "src/renamed.rs"},
                ]),
            ),
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let answer = json(&page);
    let sha = answer["sha"].as_str().unwrap().to_string();
    assert_eq!(answer["uid"], sha);
    assert_eq!(answer["branch"], "feature");
    assert_eq!(answer["parent"], base);
    assert_eq!(answer["branch_created"], false);
    assert_eq!(answer["permission"], "developer");
    assert_eq!(
        answer["changes"][3],
        json!({"op": "move", "path": "src/renamed.rs", "from": "src/old.rs"})
    );
    let location = format!("/_api/v1/repos/{}/commits?rev={sha}", fx.repo);
    assert_eq!(page.location(), location);
    assert_eq!(answer["url"], format!("http://gq.example:8080{location}"));
    assert_eq!(fx.branch("feature").await.as_deref(), Some(sha.as_str()));
    assert_eq!(fx.branch("main").await.as_deref(), Some(base.as_str()));

    let spec = fx.get("/_api/v1/openapi.json", &bob).await;
    let schemas = &spec["components"]["schemas"];
    let documented: BTreeSet<&String> = schemas["Commit"]["allOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|part| match part["$ref"].as_str() {
            Some(pointer) => &schemas[pointer.rsplit('/').next().unwrap()],
            None => part,
        })
        .flat_map(|part| part["properties"].as_object().unwrap().keys())
        .collect();
    assert_eq!(documented, answer.as_object().unwrap().keys().collect());

    let commits = fx.get(&format!("{COMMITS}?rev=feature&limit=1"), &bob).await;
    assert_eq!(commits["items"][0]["sha"], sha);
    assert_eq!(commits["items"][0]["subject"], "Change things");
    assert_eq!(
        commits["items"][0]["author"],
        json!({"name": "bob", "email": "bob@example.com"})
    );
    let tree = fx.get("/_api/v1/repos/:uid/tree?rev=feature&path=src", &bob).await;
    let names: Vec<&str> = tree["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["lib.rs", "renamed.rs"]);
    let blob = fx
        .get("/_api/v1/repos/:uid/blob?rev=feature&path=docs/new.md", &bob)
        .await;
    assert_eq!(blob["content"], "hello\n");
    let script = fx
        .get("/_api/v1/repos/:uid/blob?rev=feature&path=bin/run.sh", &bob)
        .await;
    assert_eq!(script["content"], "#!/bin/sh\n");
    assert_eq!(script["mode"], "100755");

    let raw = fx.mirror_git(&["cat-file", "commit", &sha]).await;
    assert!(raw.contains(&format!("parent {base}")), "{raw}");
    assert!(raw.contains("author bob <bob@example.com>"), "{raw}");
    assert!(
        raw.contains("committer GitQuarry <instance@noreply.gitquarry>"),
        "{raw}"
    );
    assert!(raw.contains("-----BEGIN SSH SIGNATURE-----"), "{raw}");

    let event = rx.recv_timeout(Duration::from_secs(10)).expect("no push event");
    let RepoEvent::Push { refs, pusher, .. } = event else {
        panic!("not a push event: {event:?}");
    };
    assert_eq!(pusher.as_deref(), Some("bob"));
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].refname, "refs/heads/feature");
    assert_eq!(refs[0].old.as_deref(), Some(base.as_str()));
    assert_eq!(refs[0].new.as_deref(), Some(sha.as_str()));

    let audit = fx.get("/_api/v1/tokens/self/audit", &bob).await;
    assert_eq!(audit["items"][0]["action"], "code.commit");
    assert_eq!(audit["items"][0]["repo"], "alice/proj");
}

#[tokio::test]
async fn a_commit_whose_client_left_after_it_landed_is_still_audited_and_announced() {
    let dir = tempfile::tempdir().unwrap();
    let fx = Arc::new(fixture(dir.path()).await);
    let bob = fx.token("bob").await;
    let base = fx.branch("feature").await.unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    fx.ctx.events.register(Arc::new(move |event| {
        let _ = tx.lock().unwrap().send(event);
    }));
    // The re-sync that follows the landing waits for a lock file this young,
    // which leaves the time to hang up between the two.
    let mirror = fx.ctx.open_mirror(&fx.resolved).await.unwrap().path.clone();
    let lock = mirror.join("refs/heads/held.lock");
    std::fs::write(&lock, "").unwrap();

    let request = tokio::spawn({
        let (fx, bob, base) = (Arc::clone(&fx), bob.clone(), base.clone());
        async move {
            fx.commit(&bob, body("feature", &base, json!([put("a.txt", "a\n")])))
                .await
        }
    });
    let landed = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match fx.branch("feature").await {
                Some(head) if head != base => break head,
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    });
    let sha = landed.await.expect("the commit never landed");
    request.abort();
    assert!(
        request.await.is_err_and(|e| e.is_cancelled()),
        "the request ended before its client left"
    );
    std::fs::remove_file(&lock).unwrap();

    let event = tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(10)))
        .await
        .unwrap()
        .expect("no push event");
    let RepoEvent::Push { refs, .. } = event else {
        panic!("not a push event: {event:?}");
    };
    assert_eq!(refs[0].new.as_deref(), Some(sha.as_str()));
    let audited = tokio::time::timeout(Duration::from_secs(10), async {
        while fx.get("/_api/v1/tokens/self/audit", &bob).await["items"][0]["action"] != "code.commit" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    audited.await.expect("the commit has no audit entry");
}

#[tokio::test]
async fn the_default_and_protected_branches_take_a_merge_request_instead() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    // The repo's owner, who may push to `release` over git, is refused too.
    let alice = fx.token("alice").await;
    let base = fx.branch("main").await.unwrap();

    for branch in ["main", "release"] {
        let page = fx
            .commit(&alice, body(branch, &base, json!([put("a.txt", "a\n")])))
            .await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{branch}: {}", page.body);
        let answer = json(&page);
        assert_eq!(answer["code"], "forbidden");
        assert!(
            answer["message"].as_str().unwrap().contains("merge request"),
            "{answer}"
        );
        assert!(
            answer["hint"]
                .as_str()
                .unwrap()
                .contains(&format!("/_api/v1/repos/{}/merges", fx.repo)),
            "{answer}"
        );
        assert_eq!(fx.branch(branch).await.as_deref(), Some(base.as_str()));
    }
    let page = fx
        .request(
            Method::POST,
            &format!("{COMMITS}?dry_run=true"),
            &alice,
            Some(body("main", &base, json!([put("a.txt", "a\n")])).to_string()),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
}

#[tokio::test]
async fn a_stale_base_is_refused_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob").await;
    let base = fx.branch("feature").await.unwrap();
    let first = fx
        .commit(&bob, body("feature", &base, json!([put("one.txt", "1\n")])))
        .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.body);
    let head = fx.branch("feature").await.unwrap();

    let page = fx
        .commit(&bob, body("feature", &base, json!([put("two.txt", "2\n")])))
        .await;
    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
    assert_eq!(code(&page), "stale_head");
    assert_eq!(fx.branch("feature").await, Some(head));
}

#[tokio::test]
async fn unsafe_paths_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob").await;
    let base = fx.branch("feature").await.unwrap();

    for path in [
        "../escape",
        "a/../../b",
        "/etc/passwd",
        ".git/config",
        "src/.GIT/hooks/post-checkout",
        ".git./x",
        "GIT~1/config",
        "./a",
        "a\\b",
        "a//b",
        "nul\0byte",
        ".g\u{200c}it/config",
        "-rf",
        "",
    ] {
        let page = fx.commit(&bob, body("feature", &base, json!([put(path, "x")]))).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{path:?}: {}", page.body);
        assert_eq!(code(&page), "invalid_parameter", "{path:?}");
    }
    let moved = fx
        .commit(
            &bob,
            body(
                "feature",
                &base,
                json!([{"op": "move", "from": "../src/lib.rs", "path": "lib.rs"}]),
            ),
        )
        .await;
    assert_eq!(moved.status, StatusCode::BAD_REQUEST, "{}", moved.body);
    for (changes, why) in [
        (json!([{"op": "delete", "path": "nope.txt"}]), "a missing file"),
        (json!([{"op": "delete", "path": "src"}]), "a directory"),
        (json!([put("README.md/x", "x")]), "under a file"),
        (json!([put("src", "x")]), "over a directory"),
        (
            json!([{"op": "move", "from": "src/lib.rs", "path": "README.md"}]),
            "onto a file",
        ),
        (json!([put("a.txt", "1"), put("a.txt", "2")]), "twice"),
        (
            json!([{"op": "delete", "path": "src/lib.rs"}, put("src/lib.rs/x", "2")]),
            "nested",
        ),
        (json!([put("README.md", "# proj\n")]), "no change"),
    ] {
        let page = fx.commit(&bob, body("feature", &base, changes)).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{why}: {}", page.body);
    }
    assert_eq!(fx.branch("feature").await, Some(base));
}

#[tokio::test]
async fn create_branch_makes_a_new_branch_at_base_sha() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob").await;
    let base = fx.branch("main").await.unwrap();

    let mut request = body("topic/new", &base, json!([put("t.txt", "t\n")]));
    request["create_branch"] = json!(true);
    let page = fx.commit(&bob, request.clone()).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(json(&page)["branch_created"], true);
    let sha = json(&page)["sha"].as_str().unwrap().to_string();
    assert_eq!(fx.branch("topic/new").await, Some(sha));
    assert_eq!(fx.branch("main").await, Some(base.clone()));

    let again = fx.commit(&bob, request).await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", again.body);
    assert_eq!(code(&again), "already_exists");

    let mut nested = body("main/nested", &base, json!([put("t.txt", "t\n")]));
    nested["create_branch"] = json!(true);
    let page = fx.commit(&bob, nested).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(fx.branch("main/nested").await, None);

    let mut unknown = body("other", &"0123456789abcdef".repeat(2), json!([put("t.txt", "t\n")]));
    unknown["base_sha"] = json!(format!("{}deadbeef", "0".repeat(32)));
    unknown["create_branch"] = json!(true);
    let page = fx.commit(&bob, unknown).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
    assert_eq!(fx.branch("other").await, None);

    let missing = fx.commit(&bob, body("nope", &base, json!([put("t.txt", "t\n")]))).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "{}", missing.body);
    for bad in ["HEAD", "-x", "a..b", "a.lock", "x~1"] {
        let page = fx.commit(&bob, body(bad, &base, json!([put("t.txt", "t\n")]))).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{bad}: {}", page.body);
    }
}

#[tokio::test]
async fn the_size_caps_hold() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob").await;
    let base = fx.branch("feature").await.unwrap();

    let many: Vec<Value> = (0..101).map(|i| put(&format!("f{i}.txt"), "x")).collect();
    let page = fx.commit(&bob, body("feature", &base, Value::Array(many))).await;
    assert_eq!(page.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", page.body);
    assert_eq!(code(&page), "request_too_large");

    let big = "x".repeat(1024 * 1024 + 1);
    let page = fx
        .commit(&bob, body("feature", &base, json!([put("big.txt", &big)])))
        .await;
    assert_eq!(page.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", page.body);

    let at_cap = "y".repeat(1024 * 1024);
    let page = fx
        .commit(&bob, body("feature", &base, json!([put("cap.txt", &at_cap)])))
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let base = fx.branch("feature").await.unwrap();

    let files: Vec<Value> = (0..9).map(|i| put(&format!("m{i}.txt"), &big[1..])).collect();
    let page = fx.commit(&bob, body("feature", &base, Value::Array(files))).await;
    assert_eq!(page.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", page.body);
    assert_eq!(code(&page), "request_too_large");
    assert_eq!(fx.branch("feature").await, Some(base));
}

#[tokio::test]
async fn a_token_confined_to_paths_commits_only_inside_them() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let docs = fx.token_for("bob", WRITE, &["docs"]).await;
    let base = fx.branch("feature").await.unwrap();

    for changes in [
        json!([put("src/x.rs", "x")]),
        json!([put("docs/a.md", "a"), put("README.md", "r")]),
        json!([{"op": "move", "from": "src/lib.rs", "path": "docs/lib.rs"}]),
        json!([put("docsx/a.md", "a")]),
    ] {
        let page = fx.commit(&docs, body("feature", &base, changes)).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    }
    assert_eq!(fx.branch("feature").await.as_deref(), Some(base.as_str()));
    let page = fx
        .commit(&docs, body("feature", &base, json!([put("docs/a.md", "a\n")])))
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
}

#[tokio::test]
async fn only_a_developer_through_a_write_token_commits_and_a_foreign_uid_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let base = fx.branch("feature").await.unwrap();
    let request = body("feature", &base, json!([put("a.txt", "a\n")]));

    let carol = fx.token("carol").await;
    let page = fx.commit(&carol, request.clone()).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    let read_only = fx.token_for("bob", &[ApiScope::RepoRead], &[]).await;
    let page = fx.commit(&read_only, request.clone()).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);

    let bob = fx.token("bob").await;
    let not_found = json(&fx.request(Method::GET, "/_api/v1/repos/nope", &bob, None, None).await);
    let other = gitquarry_core::domain::repo::create(&fx.ctx, "alice/other", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
        .uid;
    for uid in [
        other.as_str(),
        "0123456789abcdef0123456789abcdef",
        "0123456789ABCDEF0123456789ABCDEF",
        "not-a-uid",
    ] {
        let page = fx
            .request(
                Method::POST,
                &format!("/_api/v1/repos/{uid}/commits"),
                &bob,
                Some(request.to_string()),
                None,
            )
            .await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{uid}: {}", page.body);
        assert_eq!(json(&page), not_found, "{uid}");
    }
    assert_eq!(fx.branch("feature").await, Some(base));
}

#[tokio::test]
async fn a_dry_run_answers_the_tree_and_a_replay_answers_the_first_commit() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob").await;
    let base = fx.branch("feature").await.unwrap();
    let request = body("feature", &base, json!([put("a.txt", "a\n")])).to_string();

    let dry = fx
        .request(
            Method::POST,
            &format!("{COMMITS}?dry_run=true"),
            &bob,
            Some(request.clone()),
            None,
        )
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    let preview = json(&dry);
    assert_eq!(preview["sha"], Value::Null);
    assert_eq!(preview["uid"], Value::Null);
    assert_eq!(fx.branch("feature").await.as_deref(), Some(base.as_str()));

    let first = fx
        .request(Method::POST, COMMITS, &bob, Some(request.clone()), Some("commit-1"))
        .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.body);
    let sha = json(&first)["sha"].as_str().unwrap().to_string();
    assert_eq!(json(&first)["tree"], preview["tree"]);
    let replay = fx
        .request(Method::POST, COMMITS, &bob, Some(request), Some("commit-1"))
        .await;
    assert_eq!(replay.status, StatusCode::CREATED, "{}", replay.body);
    assert_eq!(replay.headers["idempotent-replayed"], "true");
    assert_eq!(json(&replay)["sha"], sha);
    assert_eq!(fx.branch("feature").await, Some(sha.clone()));
    let log = fx.get(&format!("{COMMITS}?rev=feature"), &bob).await;
    assert_eq!(log["items"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn the_push_rules_of_the_branch_apply_to_the_commit() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob").await;
    let base = fx.branch("feature").await.unwrap();
    let _ = gitquarry_core::domain::repo::set_require_signed_commits(&fx.ctx, &fx.resolved, "feature", Locale::En)
        .await
        .unwrap();

    let page = fx
        .commit(&bob, body("feature", &base, json!([put("a.txt", "a\n")])))
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert!(
        json(&page)["message"]
            .as_str()
            .unwrap()
            .contains("requires signed commits"),
        "{}",
        page.body
    );
    assert_eq!(fx.branch("feature").await, Some(base));
}

#[tokio::test]
async fn a_dry_run_or_a_refused_commit_leaves_no_object_in_the_mirror() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob").await;
    let base = fx.branch("feature").await.unwrap();
    let objects = || async {
        let mirror = fx.ctx.open_mirror(&fx.resolved).await.unwrap();
        let mut leftovers = std::fs::read_dir(&mirror.path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".gitquarry-tmp-"))
            .peekable();
        assert!(leftovers.peek().is_none(), "{:?}", leftovers.collect::<Vec<_>>());
        let git_dir = mirror.path.to_str().unwrap();
        git(&mirror.path, &["--git-dir", git_dir, "count-objects", "-v"]).await
    };
    let before = objects().await;
    let fresh = json!([put("fresh.txt", "never seen before\n")]);

    let dry = fx
        .request(
            Method::POST,
            &format!("{COMMITS}?dry_run=true"),
            &bob,
            Some(body("feature", &base, fresh.clone()).to_string()),
            None,
        )
        .await;
    assert_eq!(dry.status, StatusCode::OK, "{}", dry.body);
    assert_eq!(objects().await, before, "dry run");

    let refused_by_tree = json!([put("fresh.txt", "never seen before\n"), {"op": "delete", "path": "nope.txt"}]);
    let page = fx.commit(&bob, body("feature", &base, refused_by_tree)).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert_eq!(objects().await, before, "refused by the tree");

    let _ = gitquarry_core::domain::repo::set_require_signed_commits(&fx.ctx, &fx.resolved, "feature", Locale::En)
        .await
        .unwrap();
    let page = fx.commit(&bob, body("feature", &base, fresh.clone())).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(objects().await, before, "refused when landing");
    let _ = gitquarry_core::domain::repo::set_require_signed_commits(&fx.ctx, &fx.resolved, "", Locale::En)
        .await
        .unwrap();

    let page = fx.commit(&bob, body("feature", &base, fresh)).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let sha = json(&page)["sha"].as_str().unwrap().to_string();
    assert_eq!(
        fx.mirror_git(&["cat-file", "-p", &format!("{sha}:fresh.txt")])
            .await
            .trim(),
        "never seen before"
    );
    objects().await;
}

/// The client left while git was still checking the branch it was to move, with
/// its lock files taken. They can't be told from a killed git's by their age.
#[tokio::test]
async fn the_locks_of_a_check_that_outlived_its_request_are_not_removed() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob").await;
    let base = fx.branch("feature").await.unwrap();
    let mirror = fx.ctx.open_mirror(&fx.resolved).await.unwrap().path.clone();
    let (checking, go_on) = (dir.path().join("checking"), dir.path().join("go-on"));
    let hook = mirror.join("hooks/reference-transaction");
    let script = format!(
        "#!/bin/sh\n[ \"$1\" = prepared ] || exit 0\n: > '{}'\n\
         while [ -d '{}' ] && [ ! -e '{}' ]; do sleep 0.05; done\n",
        checking.display(),
        dir.path().display(),
        go_on.display()
    );
    std::fs::write(&hook, script).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

    let taken = async {
        while !checking.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        page = fx.commit(&bob, body("feature", &base, json!([put("a.txt", "a\n")]))) => {
            panic!("answered while git was checking: {}", page.body)
        }
        taken = tokio::time::timeout(Duration::from_secs(60), taken) => taken.unwrap(),
    }
    let lock = mirror.join("refs/heads/feature.lock");
    std::fs::File::open(&lock)
        .and_then(|lock| lock.set_modified(std::time::SystemTime::now() - Duration::from_secs(60)))
        .unwrap();

    fx.work.commit(&[("README.md", "# more\n")], "more").await;
    fx.work.push(&fx.resolved, "refs/heads/main").await;
    let open = fx.ctx.open_mirror(&fx.resolved);
    tokio::pin!(open);
    let early = tokio::time::timeout(Duration::from_secs(3), &mut open).await.is_ok();
    let kept = lock.exists();
    std::fs::write(&go_on, "").unwrap();

    assert!(kept, "a lock was taken from a git still at work");
    assert!(!early, "the mirror was opened while a git was at work in it");
    open.await.unwrap();
}

/// The instance's signing key is read once the tree is built, after everything the
/// request checks by itself.
#[tokio::test]
async fn a_branch_another_process_protects_during_a_commit_does_not_get_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut fx = fixture(dir.path()).await;
    let bob = fx.token("bob").await;
    let elsewhere = Arc::clone(&fx.ctx);
    let resolved = elsewhere.resolve_repo("alice/proj").await.unwrap().unwrap();
    let racing = Arc::new(Interrupted::new(
        elsewhere.backend(),
        Before::Get,
        ".conf/signing_key.json",
        async move {
            let _ = gitquarry_core::domain::repo::set_protected_branches(&elsewhere, &resolved, "feature", Locale::En)
                .await
                .unwrap();
        },
    ));
    let base = fx.branch("feature").await.unwrap();
    fx.ctx = Arc::new(AppContext {
        backend: Arc::new(s3db::CachedBackend::new(racing.clone(), s3db::CacheConfig::default())),
        cipher: Arc::clone(&fx.ctx.cipher),
        ..gitquarry_test_support::ctx(&dir.path().join("server"))
    });
    let page = fx
        .commit(&bob, body("feature", &base, json!([put("late.txt", "late\n")])))
        .await;

    assert!(racing.happened().await);
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(fx.branch("feature").await, Some(base));
}
