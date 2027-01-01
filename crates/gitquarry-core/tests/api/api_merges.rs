//! `/_api/v1/repos/{uid}/merges…` as a client sees them, through `api::router`, over a
//! real history pushed into a repo: listing, viewing, opening, commenting,
//! reviewing, editing, state changes and merging, with the token's scopes,
//! its ceiling and its owner's permission applied.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::idempotency;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::domain::merge_request as mrs;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::merge_requests::MergeRequestMeta;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Work, account, git, send};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const READ: &[ApiScope] = &[ApiScope::RepoRead];
const WRITE: &[ApiScope] = &[ApiScope::RepoWrite];
const MERGE: &[ApiScope] = &[ApiScope::RepoWrite, ApiScope::RepoMerge];

/// Branches cut from `main`'s first commit, each touching its own file, so
/// any of them merges cleanly on its own.
const TOPICS: &[&str] = &["topic-ff", "topic-merge", "topic-squash", "topic-rebase"];

struct Fixture {
    ctx: Arc<AppContext>,
    repo: Uid,
    resolved: ResolvedRepo,
    /// The tip of each branch as pushed.
    tips: BTreeMap<String, String>,
    work: Work,
}

/// `alice/proj` with `main`, the [`TOPICS`], and `clash`, which conflicts
/// with `main`'s second commit. `bob` is a developer on it, `carol` a
/// reporter.
async fn fixture(dir: &Path) -> Fixture {
    let ctx = Arc::new(gitquarry_test_support::ctx(dir));
    account(&ctx, "alice", None).await;
    account(&ctx, "bob", None).await;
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
    let base = work.commit(&[("shared.txt", "one\n")], "base").await;
    for topic in TOPICS {
        git(work.path(), &["checkout", "-q", "-b", topic, &base]).await;
        work.commit(&[(&format!("{topic}.txt"), "new\n")], &format!("add {topic}"))
            .await;
    }
    git(work.path(), &["checkout", "-q", "-b", "clash", &base]).await;
    work.commit(&[("shared.txt", "theirs\n")], "change shared on clash")
        .await;
    git(work.path(), &["checkout", "-q", "main"]).await;
    work.commit(&[("shared.txt", "ours\n")], "change shared on main").await;
    work.push(&resolved, "refs/heads/main").await;
    let tips = git(
        work.path(),
        &["for-each-ref", "--format=%(refname:short) %(objectname)", "refs/heads"],
    )
    .await
    .lines()
    .filter_map(|line| line.split_once(' '))
    .map(|(name, sha)| (name.to_string(), sha.to_string()))
    .collect();
    Fixture {
        repo: resolved.uid.clone(),
        ctx,
        resolved,
        tips,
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
            ..ApiGrant::default()
        };
        if !grant_paths.is_empty() {
            let paths = grant_paths.iter().map(|p| p.to_string()).collect::<BTreeSet<_>>();
            grant.paths.insert(self.repo.clone(), paths);
        }
        let repos = BTreeMap::from([(self.repo.clone(), Permission::Owner)]);
        let secret = domain::pat::create_api(&self.ctx, &user.unwrap().uid, "agent", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap()
            .1;
        format!("Bearer {secret}")
    }

    async fn token(&self, username: &str, scopes: &[ApiScope]) -> String {
        self.token_for(username, scopes, &[]).await
    }

    async fn call(&self, method: Method, uri: &str, bearer: &str, body: Option<Value>, key: Option<&str>) -> Page {
        self.request(method, uri, bearer, body, key, None).await
    }

    /// `uri` with `/repos/:uid/` standing for the fixture's repo.
    async fn request(
        &self,
        method: Method,
        uri: &str,
        bearer: &str,
        body: Option<Value>,
        key: Option<&str>,
        if_match: Option<&str>,
    ) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let uri = uri.replace("/repos/:uid/", &format!("/repos/{}/", self.repo));
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "gq.example:8080")
            .header(header::AUTHORIZATION, bearer);
        if let Some(key) = key {
            request = request.header(idempotency::HEADER, key);
        }
        if let Some(tag) = if_match {
            request = request.header(header::IF_MATCH, tag);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        send(&app, request.body(body).unwrap()).await
    }

    async fn get(&self, uri: &str, bearer: &str) -> Page {
        self.call(Method::GET, uri, bearer, None, None).await
    }

    async fn post(&self, uri: &str, bearer: &str, body: Value) -> Page {
        self.call(Method::POST, uri, bearer, Some(body), None).await
    }

    /// Opens a merge request from `branch` into `main` as `bearer`'s owner,
    /// returning its number.
    async fn open(&self, bearer: &str, branch: &str) -> u64 {
        let page = self
            .post(
                "/_api/v1/repos/:uid/merges",
                bearer,
                json!({"source_branch": branch, "target_branch": "main", "title": format!("Land {branch}")}),
            )
            .await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        body(&page)["number"].as_u64().unwrap()
    }

    async fn view(&self, number: u64, bearer: &str) -> Value {
        let page = self.get(&format!("/_api/v1/repos/:uid/merges/{number}"), bearer).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        body(&page)
    }

    async fn branch(&self, name: &str) -> Option<String> {
        let (manifest, _) = self.resolved.remote.get_manifest().await.unwrap();
        manifest.refs.get(&format!("refs/heads/{name}")).cloned()
    }
}

fn body(page: &Page) -> Value {
    assert_eq!(page.headers[header::CONTENT_TYPE], "application/json", "{}", page.body);
    serde_json::from_str(&page.body).unwrap()
}

fn code(page: &Page) -> String {
    body(page)["code"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn open_list_and_view_a_merge_request() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let alice_read = fx.token("alice", READ).await;

    let page = fx
        .post(
            "/_api/v1/repos/:uid/merges",
            &bob,
            json!({"source_branch": "topic-merge", "target_branch": "main"}),
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(
        page.headers[header::LOCATION],
        format!("/_api/v1/repos/{}/merges/1", fx.repo).as_str()
    );
    let created = body(&page);
    assert_eq!(created["number"], 1);
    assert_eq!(created["uid"], 1);
    assert_eq!(
        created["url"],
        format!("http://gq.example:8080/_api/v1/repos/{}/merges/1", fx.repo)
    );
    // No title given: the source tip's subject.
    assert_eq!(created["title"], "add topic-merge");
    assert_eq!(created["status"], "open");
    assert_eq!(created["author"], "bob");
    fx.open(&bob, "topic-squash").await;

    let view = fx.view(1, &alice_read).await;
    assert_eq!(view["source_repo"], "alice/proj");
    assert_eq!(view["head_sha"], fx.tips["topic-merge"].as_str());
    assert_eq!(view["mergeability"]["conflicts"], json!([]));
    assert_eq!(view["mergeability"]["fast_forwardable"], false);
    assert_eq!(view["reviews"]["items"], json!([]));
    // alice owns the repo, but a read token manages nothing.
    assert_eq!(view["can_manage"], false);
    assert_eq!(view["can_merge"], false);

    let mut seen = Vec::new();
    let mut uri = "/_api/v1/repos/:uid/merges?limit=1".to_string();
    loop {
        let page = body(&fx.get(&uri, &alice_read).await);
        seen.extend(
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|mr| mr["number"].as_u64().unwrap()),
        );
        match page["next_cursor"].as_str() {
            Some(cursor) => uri = format!("/_api/v1/repos/:uid/merges?limit=1&cursor={cursor}"),
            None => break,
        }
    }
    assert_eq!(seen, [2, 1]);

    let page = body(&fx.get("/_api/v1/repos/:uid/merges?q=SQUASH", &alice_read).await);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["number"], 2);
    let page = body(&fx.get("/_api/v1/repos/:uid/merges?status=closed", &alice_read).await);
    assert_eq!(page["items"], json!([]));
    let page = fx.get("/_api/v1/repos/:uid/merges?status=nope", &alice_read).await;
    assert_eq!(code(&page), "invalid_parameter");
    let page = fx.get("/_api/v1/repos/:uid/merges/99", &alice_read).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_token_that_does_not_name_the_repo_gets_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.open(&bob, "topic-merge").await;
    let other = gitquarry_core::domain::repo::create(&fx.ctx, "alice/other", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
        .uid;
    let (alice, _) = gitquarry_core::auth::access::get_user(fx.ctx.backend().as_ref(), &fx.ctx.cipher, "alice")
        .await
        .unwrap();
    let grant = ApiGrant {
        scopes: WRITE.iter().copied().collect(),
        ..ApiGrant::default()
    };
    let secret = domain::pat::create_api(
        &fx.ctx,
        &alice.unwrap().uid,
        "agent",
        BTreeMap::from([(other, Permission::Owner)]),
        grant,
        Lifetime::Default,
    )
    .await
    .unwrap()
    .unwrap()
    .1;
    let elsewhere = format!("Bearer {secret}");

    for page in [
        fx.get("/_api/v1/repos/:uid/merges", &elsewhere).await,
        fx.get("/_api/v1/repos/:uid/merges/1", &elsewhere).await,
        fx.post("/_api/v1/repos/:uid/merges/1/merge", &elsewhere, json!({}))
            .await,
    ] {
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
        assert_eq!(code(&page), "not_found");
    }
    assert_eq!(fx.branch("main").await.unwrap(), fx.tips["main"]);
}

#[tokio::test]
async fn a_reporter_level_token_cannot_merge() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let number = fx.open(&bob, "topic-merge").await;
    let uri = format!("/_api/v1/repos/:uid/merges/{number}/merge");

    // carol is a reporter on the repo, whatever her token allows; alice
    // owns it, but her token only reads.
    for bearer in [fx.token("carol", MERGE).await, fx.token("alice", READ).await] {
        let page = fx.post(&uri, &bearer, json!({})).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
        assert_eq!(code(&page), "forbidden");
    }
    assert_eq!(fx.view(number, &bob).await["status"], "open");
    assert_eq!(fx.branch("main").await.unwrap(), fx.tips["main"]);
}

/// What an agent's token carries: everything up to an open merge request,
/// and never the merge, even where its owner owns the repo.
#[tokio::test]
async fn a_repo_write_token_opens_a_merge_request_but_cannot_merge_it() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let alice = fx.token("alice", WRITE).await;
    let number = fx.open(&bob, "topic-merge").await;
    let uri = format!("/_api/v1/repos/:uid/merges/{number}/merge");

    for bearer in [&bob, &alice] {
        for uri in [format!("{uri}?dry_run=true"), uri.clone()] {
            let page = fx.post(&uri, bearer, json!({})).await;
            assert_eq!(page.status, StatusCode::FORBIDDEN, "{uri}: {}", page.body);
            assert_eq!(code(&page), "forbidden");
            assert!(page.body.contains("`merge:write`"), "{}", page.body);
        }
        let view = fx.view(number, bearer).await;
        assert_eq!(view["can_manage"], true);
        assert_eq!(view["can_merge"], false);
        assert_eq!(view["status"], "open");
    }
    assert_eq!(fx.branch("main").await.unwrap(), fx.tips["main"]);
}

#[tokio::test]
async fn a_repo_merge_token_reads_and_merges_and_writes_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let number = fx.open(&fx.token("bob", WRITE).await, "topic-merge").await;
    let merger = fx.token("alice", &[ApiScope::RepoMerge]).await;
    let mr = format!("/_api/v1/repos/:uid/merges/{number}");

    let view = fx.view(number, &merger).await;
    assert_eq!(view["can"], json!(["read"]));
    assert_eq!(view["can_manage"], false);
    assert_eq!(view["can_merge"], true);
    let commit = json!({"branch": "topic-ff", "base_sha": fx.tips["topic-ff"], "message": "x",
        "changes": [{"op": "put", "path": "x.txt", "content": "x"}]});
    for page in [
        fx.post(&format!("{mr}/comments"), &merger, json!({"body": "hi"})).await,
        fx.post(&format!("{mr}/close"), &merger, json!({})).await,
        fx.post("/_api/v1/repos/:uid/commits", &merger, commit).await,
    ] {
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    }

    let page = fx.post(&format!("{mr}/merge"), &merger, json!({})).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["merge_request"]["merged_by"], "alice");
}

#[tokio::test]
async fn repo_admin_still_merges() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let admin = fx.token("alice", &[ApiScope::RepoAdmin]).await;
    let number = fx.open(&admin, "topic-merge").await;
    assert_eq!(fx.view(number, &admin).await["can_merge"], true);
    let page = fx
        .post(&format!("/_api/v1/repos/:uid/merges/{number}/merge"), &admin, json!({}))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
}

#[tokio::test]
async fn a_path_confined_token_reaches_no_merge_request() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let number = fx.open(&fx.token("bob", WRITE).await, "topic-merge").await;
    let confined = fx.token_for("alice", MERGE, &["docs"]).await;
    let mr = format!("/_api/v1/repos/:uid/merges/{number}");
    let open = json!({"source_branch": "topic-squash", "target_branch": "main"});
    for page in [
        fx.get("/_api/v1/repos/:uid/merges", &confined).await,
        fx.get(&mr, &confined).await,
        fx.post("/_api/v1/repos/:uid/merges", &confined, open).await,
        fx.post(&format!("{mr}/comments"), &confined, json!({"body": "hi"}))
            .await,
        fx.post(&format!("{mr}/close"), &confined, json!({})).await,
        fx.post(&format!("{mr}/merge"), &confined, json!({})).await,
        fx.call(Method::PATCH, &mr, &confined, Some(json!({"title": "x"})), None)
            .await,
    ] {
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    }
    assert_eq!(fx.branch("main").await.unwrap(), fx.tips["main"]);
}

#[tokio::test]
async fn the_same_idempotency_key_opens_one_merge_request() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let request = json!({"source_branch": "topic-merge", "target_branch": "main", "title": "Once"});

    let mut answers = Vec::new();
    for _ in 0..2 {
        let page = fx
            .call(
                Method::POST,
                "/_api/v1/repos/:uid/merges",
                &bob,
                Some(request.clone()),
                Some("open-topic-merge"),
            )
            .await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        answers.push(body(&page)["number"].as_u64().unwrap());
    }
    assert_eq!(answers, [1, 1]);
    let page = body(&fx.get("/_api/v1/repos/:uid/merges?status=all", &bob).await);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_dry_run_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", MERGE).await;

    let page = fx
        .post(
            "/_api/v1/repos/:uid/merges?dry_run=true",
            &bob,
            json!({"source_branch": "topic-merge", "target_branch": "main", "title": "Try"}),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["number"], Value::Null);
    assert_eq!(body(&page)["title"], "Try");
    let page = body(&fx.get("/_api/v1/repos/:uid/merges?status=all", &bob).await);
    assert_eq!(page["items"], json!([]));
    let page = fx
        .post(
            "/_api/v1/repos/:uid/merges?dry_run=true",
            &bob,
            json!({"source_branch": "nope", "target_branch": "main"}),
        )
        .await;
    assert_eq!(code(&page), "invalid_parameter", "{}", page.body);

    let number = fx.open(&bob, "topic-merge").await;
    let page = fx
        .post(
            &format!("/_api/v1/repos/:uid/merges/{number}/merge?dry_run=true"),
            &bob,
            json!({"strategy": "squash", "delete_source_branch": true}),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["merge_commit_sha"], Value::Null);
    assert_eq!(body(&page)["head_sha"], fx.tips["topic-merge"].as_str());
    let page = fx
        .post(
            &format!("/_api/v1/repos/:uid/merges/{number}/close?dry_run=true"),
            &bob,
            json!({}),
        )
        .await;
    assert_eq!(body(&page)["status"], "closed", "{}", page.body);
    let page = fx
        .post(
            &format!("/_api/v1/repos/:uid/merges/{number}/comments?dry_run=true"),
            &bob,
            json!({"body": "looks fine"}),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["id"], Value::Null);
    let page = fx
        .call(
            Method::PATCH,
            &format!("/_api/v1/repos/:uid/merges/{number}?dry_run=true"),
            &bob,
            Some(json!({"title": "Renamed"})),
            None,
        )
        .await;
    assert_eq!(body(&page)["title"], "Renamed", "{}", page.body);

    let view = fx.view(number, &bob).await;
    assert_eq!(view["status"], "open");
    assert_eq!(view["title"], "Land topic-merge");
    assert_eq!(view["comments"], json!([]));
    assert_eq!(fx.branch("main").await.unwrap(), fx.tips["main"]);
    assert_eq!(fx.branch("topic-merge").await.unwrap(), fx.tips["topic-merge"]);
}

#[tokio::test]
async fn a_review_is_bound_to_the_head_its_reviewer_saw() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let alice = fx.token("alice", WRITE).await;
    let bob = fx.token("bob", WRITE).await;
    let number = fx.open(&alice, "topic-merge").await;
    let uri = format!("/_api/v1/repos/:uid/merges/{number}/reviews");
    let head = fx.tips["topic-merge"].as_str();

    let page = fx
        .post(&uri, &bob, json!({"verdict": "approved", "head_sha": fx.tips["main"]}))
        .await;
    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
    assert_eq!(code(&page), "stale_head");
    let page = fx
        .post(&uri, &alice, json!({"verdict": "approved", "head_sha": head}))
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);

    let page = fx
        .post(
            &uri,
            &bob,
            json!({"verdict": "approved", "body": "ship it", "head_sha": head}),
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(body(&page)["verdict"], "approved");
    let view = fx.view(number, &bob).await;
    assert_eq!(view["reviews"]["approved_by"], json!(["bob"]));
    assert_eq!(view["reviews"]["items"][0]["current"], true);
}

/// What the lists name is what a merge would count; the reviews themselves stay.
#[tokio::test]
async fn a_reviewer_without_a_grant_is_not_listed_as_approving_or_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let alice = fx.token("alice", WRITE).await;
    let number = fx.open(&alice, "topic-merge").await;
    let uri = format!("/_api/v1/repos/:uid/merges/{number}/reviews");
    let head = fx.tips["topic-merge"].as_str();
    for (name, verdict) in [("bob", "approved"), ("carol", "changes_requested")] {
        let token = fx.token(name, WRITE).await;
        let page = fx
            .post(&uri, &token, json!({"verdict": verdict, "head_sha": head}))
            .await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    }
    let view = fx.view(number, &alice).await;
    assert_eq!(view["reviews"]["approved_by"], json!(["bob"]));
    assert_eq!(view["reviews"]["changes_requested_by"], json!(["carol"]));

    for name in ["bob", "carol"] {
        let _ = gitquarry_core::domain::repo::set_permission(&fx.ctx, &fx.repo, name, None, Locale::En)
            .await
            .unwrap();
    }
    let view = fx.view(number, &alice).await;
    assert_eq!(view["reviews"]["approved_by"], json!([]));
    assert_eq!(view["reviews"]["changes_requested_by"], json!([]));
    assert_eq!(view["reviews"]["items"].as_array().unwrap().len(), 2);
}

/// The indentation of the first line makes a Markdown code block.
#[tokio::test]
async fn comments_and_reviews_keep_the_indentation_they_start_with() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let carol = fx.token("carol", WRITE).await;
    let bob = fx.token("bob", MERGE).await;
    let number = fx.open(&bob, "topic-squash").await;
    let at = |op: &str| format!("/_api/v1/repos/:uid/merges/{number}/{op}");
    let typed = "\n \n    let a;\n    let b;\n\n";
    let kept = "    let a;\n    let b;";

    let page = fx.post(&at("comments"), &carol, json!({ "body": typed })).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(body(&page)["body"], kept);
    let head = fx.view(number, &carol).await["head_sha"].clone();
    let review = json!({ "verdict": "commented", "body": typed, "head_sha": head });
    let page = fx.post(&at("reviews"), &carol, review).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(body(&page)["body"], kept);

    let view = fx.view(number, &carol).await;
    assert_eq!(view["comments"][0]["body"], kept);
    let reviews = body(&fx.get(&at("reviews"), &carol).await);
    assert_eq!(reviews["items"][0]["body"], kept);
}

#[tokio::test]
async fn comment_edit_and_state_changes_follow_the_web_ui_rules() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let carol = fx.token("carol", WRITE).await;
    let bob = fx.token("bob", MERGE).await;
    let mine = fx.open(&carol, "topic-merge").await;
    let bobs = fx.open(&bob, "topic-squash").await;
    let mr = |number: u64| format!("/_api/v1/repos/:uid/merges/{number}");
    let at = |op: &str, number: u64| format!("{}/{op}", mr(number));

    let page = fx.post(&at("comments", bobs), &carol, json!({"body": "  "})).await;
    assert_eq!(code(&page), "invalid_parameter", "{}", page.body);
    let page = fx
        .post(
            &at("comments", bobs),
            &carol,
            json!({"body": "why?", "anchor": {"path": "topic-squash.txt", "line": 1}}),
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let comments = fx.view(bobs, &carol).await["comments"].clone();
    assert_eq!(comments[0]["body"], "why?");
    assert_eq!(comments[0]["anchor"]["side"], "new");

    // carol, a reporter, manages her own merge request but not bob's.
    let page = fx.post(&at("close", bobs), &carol, json!({})).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    let page = fx
        .call(
            Method::PATCH,
            &mr(bobs),
            &carol,
            Some(json!({"title": "mine now"})),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    let page = fx.post(&at("close", mine), &carol, json!({})).await;
    assert_eq!(body(&page)["status"], "closed", "{}", page.body);
    let page = fx.post(&at("close", mine), &carol, json!({})).await;
    assert_eq!(page.status, StatusCode::CONFLICT);
    assert_eq!(code(&page), "invalid_state");
    let page = fx.post(&at("reopen", mine), &carol, json!({})).await;
    assert_eq!(body(&page)["status"], "open", "{}", page.body);

    let page = fx
        .call(
            Method::PATCH,
            &mr(bobs),
            &bob,
            Some(json!({"title": "Squash it", "assignees": ["carol"], "labels": ["nope"]})),
            None,
        )
        .await;
    assert_eq!(code(&page), "invalid_parameter", "{}", page.body);
    let page = fx
        .call(
            Method::PATCH,
            &mr(bobs),
            &bob,
            Some(json!({"title": "Squash it", "assignees": ["carol"], "reviewers": ["alice"]})),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let view = fx.view(bobs, &bob).await;
    assert_eq!(view["title"], "Squash it");
    assert_eq!(view["assignees"], json!(["carol"]));
    assert_eq!(view["requested_reviewers"], json!(["alice"]));

    let page = fx.post(&at("draft", bobs), &bob, json!({})).await;
    assert_eq!(body(&page)["draft"], true, "{}", page.body);
    let page = fx.post(&at("merge", bobs), &bob, json!({})).await;
    assert_eq!(code(&page), "invalid_state", "{}", page.body);
    let page = fx.post(&at("ready", bobs), &bob, json!({})).await;
    assert_eq!(body(&page)["draft"], false, "{}", page.body);
}

#[tokio::test]
async fn merge_lands_with_each_strategy() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", MERGE).await;
    let at = |number: u64| format!("/_api/v1/repos/:uid/merges/{number}/merge");

    // Only cut from main's tip can fast-forward; the topics fork earlier.
    let page = fx
        .post(
            &at(fx.open(&bob, "topic-ff").await),
            &bob,
            json!({"strategy": "fast_forward"}),
        )
        .await;
    assert_eq!(code(&page), "merge_blocked", "{}", page.body);

    for (topic, strategy, parents) in [
        ("topic-merge", "merge", 2),
        ("topic-squash", "squash", 1),
        ("topic-rebase", "rebase", 1),
    ] {
        let number = fx.open(&bob, topic).await;
        let page = fx
            .post(
                &at(number),
                &bob,
                json!({"strategy": strategy, "delete_source_branch": topic == "topic-squash"}),
            )
            .await;
        assert_eq!(page.status, StatusCode::OK, "{strategy}: {}", page.body);
        let merged = body(&page);
        let sha = merged["merge_commit_sha"].as_str().unwrap().to_string();
        assert_eq!(merged["merge_request"]["status"], "merged");
        assert_eq!(merged["merge_request"]["merged_by"], "bob");
        assert_eq!(merged["source_branch_deleted"], topic == "topic-squash");
        assert_eq!(fx.branch("main").await.unwrap(), sha, "{strategy}");
        let mirror = fx.ctx.open_mirror(&fx.resolved).await.unwrap();
        let line = git(&mirror.path, &["rev-list", "--parents", "-n", "1", &sha]).await;
        assert_eq!(line.split(' ').count() - 1, parents, "{strategy}");
    }
    assert_eq!(fx.branch("topic-squash").await, None);
    assert!(fx.branch("topic-merge").await.is_some());

    let page = fx.post(&at(2), &bob, json!({"strategy": "merge"})).await;
    assert_eq!(code(&page), "invalid_state", "{}", page.body);
}

/// bob lost his grant on another instance, and this one's cache still has it.
#[tokio::test]
async fn a_merger_who_has_just_lost_their_grant_does_not_merge() {
    let dir = tempfile::tempdir().unwrap();
    let other = fixture(&dir.path().join("other")).await;
    let ctx = Arc::new(AppContext {
        backend: Arc::new(s3db::CachedBackend::new(
            other.ctx.backend(),
            s3db::CacheConfig::default(),
        )),
        cipher: Arc::clone(&other.ctx.cipher),
        ..gitquarry_test_support::ctx(&dir.path().join("server"))
    });
    let fx = Fixture {
        repo: other.repo.clone(),
        resolved: ResolvedRepo {
            uid: other.repo.clone(),
            remote: ctx.remote_for_uid(&other.repo),
        },
        ctx,
        tips: other.tips.clone(),
        work: other.work,
    };
    let bob = fx.token("bob", MERGE).await;
    let number = fx.open(&bob, "topic-merge").await;
    let main = fx.branch("main").await;
    fx.view(number, &bob).await;
    let _ = gitquarry_core::domain::repo::set_permission(
        &other.ctx,
        &other.repo,
        "bob",
        Some(Permission::Reporter),
        Locale::En,
    )
    .await
    .unwrap();

    for query in ["?dry_run=true", ""] {
        let uri = format!("/_api/v1/repos/:uid/merges/{number}/merge{query}");
        let page = fx.post(&uri, &bob, json!({})).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{uri}: {}", page.body);
    }
    assert_eq!(fx.branch("main").await, main);
}

/// carol was required when she lost her grant: on this private repo she can't
/// even see the merge request, so the block never lifts by itself. It must
/// hold (nobody reviewed), and say why and how it is lifted.
#[tokio::test]
async fn a_required_reviewer_without_a_grant_blocks_and_the_refusal_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", MERGE).await;
    let carol = fx.token("carol", WRITE).await;
    let number = fx.open(&bob, "topic-merge").await;
    let merge = format!("/_api/v1/repos/:uid/merges/{number}/merge");
    let require = async |names: &str| {
        gitquarry_core::domain::repo::set_required_reviewers(&fx.ctx, &fx.resolved, names, Locale::En)
            .await
            .unwrap()
    };
    let _ = require("alice, carol").await;

    let page = fx.post(&merge, &bob, json!({})).await;
    assert_eq!(code(&page), "merge_blocked", "{}", page.body);
    assert!(page.body.contains("alice, carol"), "{}", page.body);
    assert!(!page.body.contains("without access"), "{}", page.body);

    let _ = gitquarry_core::domain::repo::set_permission(&fx.ctx, &fx.repo, "carol", None, Locale::En)
        .await
        .unwrap();
    let review = fx
        .post(
            &format!("/_api/v1/repos/:uid/merges/{number}/reviews"),
            &carol,
            json!({"verdict": "approved", "head_sha": fx.tips["topic-merge"]}),
        )
        .await;
    assert_eq!(review.status, StatusCode::NOT_FOUND, "{}", review.body);

    for uri in [merge.clone(), format!("{merge}?dry_run=true")] {
        let page = fx.post(&uri, &bob, json!({})).await;
        assert_eq!(code(&page), "merge_blocked", "{uri}: {}", page.body);
        assert!(
            page.body.contains("without access granted on this repo: carol"),
            "{uri}: {}",
            page.body
        );
        assert!(page.body.contains("required reviewers"), "{uri}: {}", page.body);
    }

    let _ = require("").await;
    let page = fx.post(&merge, &bob, json!({})).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
}

#[tokio::test]
async fn fast_forward_moves_main_to_the_source_tip() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", MERGE).await;
    git(fx.work.path(), &["checkout", "-q", "-b", "ahead", "main"]).await;
    let tip = fx.work.commit(&[("ahead.txt", "next\n")], "ahead of main").await;
    fx.work.push(&fx.resolved, "refs/heads/main").await;

    let number = fx.open(&bob, "ahead").await;
    assert_eq!(fx.view(number, &bob).await["mergeability"]["fast_forwardable"], true);
    let page = fx
        .post(
            &format!("/_api/v1/repos/:uid/merges/{number}/merge"),
            &bob,
            json!({"strategy": "fast_forward"}),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["merge_commit_sha"], tip.as_str());
    assert_eq!(fx.branch("main").await.unwrap(), tip);
}

#[tokio::test]
async fn a_conflicting_merge_is_refused_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", MERGE).await;
    let number = fx.open(&bob, "clash").await;
    assert_eq!(
        fx.view(number, &bob).await["mergeability"]["conflicts"],
        json!(["shared.txt"])
    );

    let page = fx
        .post(&format!("/_api/v1/repos/:uid/merges/{number}/merge"), &bob, json!({}))
        .await;
    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
    assert_eq!(code(&page), "merge_conflict");
    assert!(body(&page)["message"].as_str().unwrap().contains("shared.txt"));
    assert_eq!(fx.branch("main").await.unwrap(), fx.tips["main"]);
    assert_eq!(fx.view(number, &bob).await["status"], "open");
}

fn etag(page: &Page) -> String {
    page.headers[header::ETAG].to_str().unwrap().to_string()
}

#[tokio::test]
async fn a_merge_request_answers_in_the_resource_envelope() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let number = fx.open(&bob, "topic-merge").await;

    let view = fx.view(number, &bob).await;
    assert_eq!(view["uid"], number);
    assert_eq!(view["number"], number);
    assert_eq!(
        view["url"],
        format!("http://gq.example:8080/_api/v1/repos/{}/merges/{number}", fx.repo)
    );
    let created = view["created_at"].as_str().unwrap();
    assert!(created.len() == 20 && created.ends_with('Z'), "{created}");
    assert!(view["updated_at"].is_string());
    assert_eq!(view["permission"], "developer");
    assert_eq!(view["can"], json!(["read", "write"]));

    let reader = fx.view(number, &fx.token("carol", READ).await).await;
    assert_eq!(reader["permission"], "reporter");
    assert_eq!(reader["can"], json!(["read"]));
    let listed = body(&fx.get("/_api/v1/repos/:uid/merges", &bob).await);
    assert_eq!(listed["items"][0]["uid"], number);
    assert_eq!(listed["items"][0]["can"], json!(["read", "write"]));
    assert_eq!(listed["items"][0]["created_at"], view["created_at"]);
}

#[tokio::test]
async fn if_match_applies_a_write_only_to_the_version_read() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", MERGE).await;
    let number = fx.open(&bob, "topic-merge").await;
    let mr = format!("/_api/v1/repos/:uid/merges/{number}");

    let first = fx.get(&mr, &bob).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let read = etag(&first);
    assert_eq!(etag(&fx.get(&mr, &bob).await), read, "the same version, the same tag");
    fx.post(&format!("{mr}/comments"), &bob, json!({"body": "first"})).await;
    assert_ne!(etag(&fx.get(&mr, &bob).await), read);

    let rename = json!({"title": "Renamed"});
    for (method, uri, payload) in [
        (Method::PATCH, mr.clone(), rename.clone()),
        (Method::POST, format!("{mr}/close"), json!({})),
        (Method::POST, format!("{mr}/merge"), json!({})),
    ] {
        let page = fx.request(method, &uri, &bob, Some(payload), None, Some(&read)).await;
        assert_eq!(page.status, StatusCode::PRECONDITION_FAILED, "{uri}: {}", page.body);
        assert_eq!(code(&page), "precondition_failed");
    }
    let view = fx.view(number, &bob).await;
    assert_eq!(view["title"], "Land topic-merge");
    assert_eq!(view["status"], "open");
    assert_eq!(fx.branch("main").await.unwrap(), fx.tips["main"]);

    let current = etag(&fx.get(&mr, &bob).await);
    let page = fx
        .request(Method::PATCH, &mr, &bob, Some(rename), None, Some(&current))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["title"], "Renamed");
    let page = fx
        .request(
            Method::POST,
            &format!("{mr}/merge"),
            &bob,
            Some(json!({})),
            None,
            Some("*"),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["merge_request"]["status"], "merged");
}

#[tokio::test]
async fn a_malformed_or_missing_number_answers_as_one_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", MERGE).await;
    fx.open(&bob, "topic-merge").await;
    let reference = fx.get("/_api/v1/repos/:uid/merges/99", &bob).await;
    assert_eq!(reference.status, StatusCode::NOT_FOUND);
    assert_eq!(code(&reference), "not_found");

    for number in ["0", "01", "+1", "-1", "abc", "1.0", "18446744073709551616", "99"] {
        let mr = format!("/_api/v1/repos/:uid/merges/{number}");
        for page in [
            fx.get(&mr, &bob).await,
            fx.call(Method::PATCH, &mr, &bob, Some(json!({"title": "x"})), None)
                .await,
            fx.post(&format!("{mr}/comments"), &bob, json!({"body": "hi"})).await,
            fx.post(&format!("{mr}/reviews"), &bob, json!({"verdict": "commented"}))
                .await,
            fx.post(&format!("{mr}/close"), &bob, json!({})).await,
            fx.post(&format!("{mr}/merge"), &bob, json!({})).await,
        ] {
            assert_eq!(page.status, StatusCode::NOT_FOUND, "{number}: {}", page.body);
            assert_eq!(page.body, reference.body, "{number}");
        }
    }
}

#[tokio::test]
async fn an_unknown_or_malformed_uid_answers_as_a_repo_the_token_cannot_read() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.open(&bob, "topic-merge").await;
    let reference = fx.get("/_api/v1/repos/not-a-uid/merges", &bob).await;
    assert_eq!(reference.status, StatusCode::NOT_FOUND);
    for repo in [Uid::new().to_string(), fx.repo.to_string().to_uppercase()] {
        for page in [
            fx.get(&format!("/_api/v1/repos/{repo}/merges"), &bob).await,
            fx.get(&format!("/_api/v1/repos/{repo}/merges/1"), &bob).await,
            fx.post(&format!("/_api/v1/repos/{repo}/merges/1/merge"), &bob, json!({}))
                .await,
        ] {
            assert_eq!(page.status, StatusCode::NOT_FOUND, "{repo}: {}", page.body);
            assert_eq!(page.body, reference.body, "{repo}");
        }
    }
}

#[tokio::test]
async fn the_name_addressed_merge_routes_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let number = fx.open(&bob, "topic-merge").await;
    for (method, op) in [
        (Method::GET, "list"),
        (Method::GET, "view"),
        (Method::POST, "create"),
        (Method::POST, "comment"),
        (Method::POST, "review"),
        (Method::PATCH, "edit"),
        (Method::POST, "close"),
        (Method::POST, "merge"),
    ] {
        let uri = format!("/_api/v1/merges/{op}/alice/proj?number={number}");
        let page = fx.call(method, &uri, &bob, Some(json!({})), None).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{uri}: {}", page.body);
        assert_eq!(code(&page), "not_found");
    }
    assert_eq!(fx.view(number, &bob).await["status"], "open");
}

#[tokio::test]
async fn a_push_to_the_source_fails_a_merge_under_the_tag_read_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", MERGE).await;
    let number = fx.open(&bob, "topic-merge").await;
    let mr = format!("/_api/v1/repos/:uid/merges/{number}");
    let read = etag(&fx.get(&mr, &bob).await);

    git(fx.work.path(), &["checkout", "-q", "topic-merge"]).await;
    fx.work.commit(&[("late.txt", "late\n")], "late change").await;
    fx.work.push(&fx.resolved, "refs/heads/main").await;

    let merge = format!("{mr}/merge");
    let page = fx
        .request(Method::POST, &merge, &bob, Some(json!({})), None, Some(&read))
        .await;
    assert_eq!(page.status, StatusCode::PRECONDITION_FAILED, "{}", page.body);
    assert_eq!(fx.branch("main").await.unwrap(), fx.tips["main"]);
}

/// The push's hook stores the new head from a process of its own, so the
/// server's cache still has the one the client read.
#[tokio::test]
async fn a_push_the_cache_has_not_seen_fails_a_merge_under_the_tag_read_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut fx = fixture(dir.path()).await;
    let bob = fx.token("bob", MERGE).await;
    let number = fx.open(&bob, "topic-merge").await;
    let bucket = fx.ctx.backend();
    fx.ctx = Arc::new(AppContext {
        backend: Arc::new(s3db::CachedBackend::new(bucket, s3db::CacheConfig::default())),
        cipher: Arc::clone(&fx.ctx.cipher),
        ..gitquarry_test_support::ctx(&dir.path().join("server"))
    });
    let mr = format!("/_api/v1/repos/:uid/merges/{number}");
    let read = etag(&fx.get(&mr, &bob).await);

    git(fx.work.path(), &["checkout", "-q", "topic-merge"]).await;
    fx.work.commit(&[("late.txt", "late\n")], "late change").await;
    fx.work.push(&fx.resolved, "refs/heads/main").await;

    let merge = format!("{mr}/merge");
    let page = fx
        .request(Method::POST, &merge, &bob, Some(json!({})), None, Some(&read))
        .await;
    assert_eq!(page.status, StatusCode::PRECONDITION_FAILED, "{}", page.body);
    assert_eq!(fx.branch("main").await.unwrap(), fx.tips["main"]);
}

#[tokio::test]
async fn the_source_repo_of_a_new_merge_request_is_a_uid() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let open = |source: Value| json!({"source_repo": source, "source_branch": "topic-merge", "target_branch": "main"});

    let reference = fx.get(&format!("/_api/v1/repos/{}/merges", Uid::new()), &bob).await;
    assert_eq!(reference.status, StatusCode::NOT_FOUND);
    for source in [json!("alice/proj"), json!(Uid::new().to_string()), json!("not-a-uid")] {
        let page = fx.post("/_api/v1/repos/:uid/merges", &bob, open(source.clone())).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{source}: {}", page.body);
        assert_eq!(page.body, reference.body, "{source}");
    }
    let page = fx
        .post("/_api/v1/repos/:uid/merges", &bob, open(json!(fx.repo.to_string())))
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(body(&page)["source_repo_uid"], fx.repo.to_string());
}

#[tokio::test]
async fn closing_reopening_and_editing_over_the_api_name_the_tokens_owner() {
    use gitquarry_core::events::{MergeRequestAction, RepoEvent};

    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let alice = fx.token("alice", WRITE).await;
    let number = fx.open(&bob, "topic-merge").await;
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    fx.ctx.events.register(Arc::new(move |event| {
        if let RepoEvent::MergeRequest { action, actor, .. } = event {
            sink.lock().unwrap().push((action, actor));
        }
    }));
    let mr = format!("/_api/v1/repos/:uid/merges/{number}");

    for op in ["close", "reopen"] {
        let page = fx.post(&format!("{mr}/{op}"), &alice, json!({})).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    }
    let page = fx
        .call(Method::PATCH, &mr, &alice, Some(json!({"title": "renamed"})), None)
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    let seen = seen.lock().unwrap();
    assert!(
        matches!(
            seen.as_slice(),
            [
                (MergeRequestAction::Closed, Some(a)),
                (MergeRequestAction::Reopened, Some(b)),
                (MergeRequestAction::Updated, Some(c)),
            ] if a == "alice" && b == "alice" && c == "alice"
        ),
        "{seen:?}"
    );
}

#[tokio::test]
async fn a_token_confined_on_the_source_fork_cannot_open_a_merge_request_from_it() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let (bob, _) = gitquarry_core::auth::access::get_user(fx.ctx.backend().as_ref(), &fx.ctx.cipher, "bob")
        .await
        .unwrap();
    let bob = bob.unwrap().uid;
    let fork = gitquarry_core::domain::repo::fork(
        &fx.ctx,
        &fx.resolved,
        "bob/proj",
        None,
        gitquarry_core::storage::entities::OwnerRef::User(bob.clone()),
        "bob",
        Locale::En,
    )
    .await
    .unwrap()
    .unwrap()
    .uid;
    let bearer = |paths: BTreeMap<Uid, BTreeSet<String>>| {
        let (ctx, bob) = (&fx.ctx, &bob);
        let repos = BTreeMap::from([(fx.repo.clone(), Permission::Owner), (fork.clone(), Permission::Owner)]);
        async move {
            let grant = ApiGrant {
                scopes: WRITE.iter().copied().collect(),
                paths,
                ..ApiGrant::default()
            };
            let secret = domain::pat::create_api(ctx, bob, "agent", repos, grant, Lifetime::Default)
                .await
                .unwrap()
                .unwrap()
                .1;
            format!("Bearer {secret}")
        }
    };
    let open = json!({"source_repo": fork.to_string(), "source_branch": "topic-merge", "target_branch": "main"});

    let confined = bearer(BTreeMap::from([(fork.clone(), BTreeSet::from(["docs".to_string()]))])).await;
    let page = fx.post("/_api/v1/repos/:uid/merges", &confined, open.clone()).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert!(page.body.contains("spans all of it"), "{}", page.body);

    let page = fx
        .post("/_api/v1/repos/:uid/merges", &bearer(BTreeMap::new()).await, open)
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(body(&page)["source_repo_uid"], fork.to_string());
}

/// `source_repo` names a repo other than the one in the path, so it takes
/// what the token reaches there, not what it reaches on the target.
#[tokio::test]
async fn a_source_fork_is_named_only_to_a_token_that_may_see_it() {
    use gitquarry_core::auth::access::get_user;
    use gitquarry_core::domain::repo;

    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let (bob, _) = get_user(fx.ctx.backend().as_ref(), &fx.ctx.cipher, "bob")
        .await
        .unwrap();
    let (carol, _) = get_user(fx.ctx.backend().as_ref(), &fx.ctx.cipher, "carol")
        .await
        .unwrap();
    let (bob, carol) = (bob.unwrap().uid, carol.unwrap().uid);
    let owner = gitquarry_core::storage::entities::OwnerRef::User(bob.clone());
    let fork = repo::fork(
        &fx.ctx,
        &fx.resolved,
        "bob/proj",
        None,
        owner.clone(),
        "bob",
        Locale::En,
    )
    .await
    .unwrap()
    .unwrap();
    let set_visibility = async |visibility| {
        let patch = repo::ConfPatch {
            description: None,
            owner: Some(owner.clone()),
            visibility,
            archived: false,
            is_template: false,
        };
        let _ = repo::set_conf(&fx.ctx, &fork, patch).await.unwrap();
    };
    set_visibility(Visibility::Private).await;
    let naming_both = async |owner: &Uid| {
        let grant = ApiGrant {
            scopes: WRITE.iter().copied().collect(),
            ..ApiGrant::default()
        };
        let repos = BTreeMap::from([
            (fx.repo.clone(), Permission::Owner),
            (fork.uid.clone(), Permission::Owner),
        ]);
        let made = domain::pat::create_api(&fx.ctx, owner, "agent", repos, grant, Lifetime::Default).await;
        format!("Bearer {}", made.unwrap().unwrap().1)
    };
    let bob_both = naming_both(&bob).await;
    let bob_target_only = fx.token("bob", READ).await;
    let carol_both = naming_both(&carol).await;
    let open = json!({"source_repo": fork.uid.to_string(), "source_branch": "topic-merge", "target_branch": "main"});
    let page = fx.post("/_api/v1/repos/:uid/merges", &bob_both, open).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let number = body(&page)["number"].as_u64().unwrap();
    let named = async |bearer: &str| fx.view(number, bearer).await["source_repo"].clone();

    assert_eq!(named(&bob_both).await, "bob/proj");
    assert_eq!(named(&bob_target_only).await, Value::Null);
    assert_eq!(named(&carol_both).await, Value::Null);
    set_visibility(Visibility::Public).await;
    assert_eq!(named(&bob_target_only).await, "bob/proj");
    assert_eq!(named(&carol_both).await, "bob/proj");

    repo::delete(&fx.ctx, &fork, "bob/proj").await.unwrap();
    for bearer in [&bob_both, &bob_target_only, &carol_both] {
        assert_eq!(named(bearer).await, Value::Null);
    }
    let config = format!("repos/{}/.conf/config.json", fork.uid);
    let _ = fx.ctx.backend().delete(&config).await.unwrap();
    assert_eq!(named(&bob_both).await, Value::Null);
}

/// `topic-merge` of `bob/proj`, a fork of the fixture's repo, into `main`.
async fn open_from_fork(fx: &Fixture) -> (ResolvedRepo, MergeRequestMeta) {
    let (bob, _) = gitquarry_core::auth::access::get_user(fx.ctx.backend().as_ref(), &fx.ctx.cipher, "bob")
        .await
        .unwrap();
    let owner = gitquarry_core::storage::entities::OwnerRef::User(bob.unwrap().uid);
    let fork = gitquarry_core::domain::repo::fork(&fx.ctx, &fx.resolved, "bob/proj", None, owner, "bob", Locale::En)
        .await
        .unwrap()
        .unwrap();
    let new = mrs::NewMergeRequest {
        source_repo: &fork.uid,
        source_branch: "topic-merge",
        target_branch: "main",
        title: "From a fork",
        description: "d",
        author: "bob",
    };
    let mr = mrs::create(&fx.ctx, &fx.resolved, new, Locale::En).await.unwrap();
    (fork, mr)
}

/// A deleted fork keeps its objects until it is purged, so it takes a check
/// to stop a merge request from reading or landing them meanwhile.
#[tokio::test]
async fn a_merge_request_from_a_deleted_fork_shows_no_diff_and_cannot_be_merged_until_restored() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let (fork, mr) = open_from_fork(&fx).await;
    let bob = fx.token("bob", MERGE).await;
    let merge = format!("/_api/v1/repos/:uid/merges/{}/merge", mr.number);
    let main = fx.branch("main").await;

    gitquarry_core::domain::repo::delete(&fx.ctx, &fork, "bob/proj")
        .await
        .unwrap();
    {
        let mirror = fx.ctx.open_mirror_read(&fx.resolved).await.unwrap();
        let shown = mrs::diff(&fx.ctx, &fx.resolved, &mirror.path, &mr, u64::MAX)
            .await
            .unwrap();
        assert_eq!((shown.diff.as_str(), shown.stat.as_str()), ("", ""));
        assert!(shown.commits.is_empty());
        assert_eq!(shown.head_sha, None);
        let conflicts = mrs::conflicts(&fx.ctx, &fx.resolved, &mirror.path, &mr).await;
        assert_eq!(conflicts.unwrap(), None);
        let fast_forwardable = mrs::fast_forwardable(&fx.ctx, &fx.resolved, &mirror.path, &mr).await;
        assert!(!fast_forwardable.unwrap());
    }
    let view = fx.view(mr.number, &bob).await;
    assert_eq!(view["head_sha"], Value::Null);
    assert_eq!(view["mergeability"], Value::Null);
    for uri in [format!("{merge}?dry_run=true"), merge.clone()] {
        let page = fx.post(&uri, &bob, json!({})).await;
        assert_eq!(code(&page), "merge_blocked", "{uri}: {}", page.body);
        assert!(page.body.contains("no longer exists"), "{uri}: {}", page.body);
    }
    assert_eq!(fx.branch("main").await, main);

    gitquarry_core::domain::repo::restore(&fx.ctx, &fork).await.unwrap();
    let page = fx.post(&merge, &bob, json!({})).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
}

#[tokio::test]
async fn viewing_a_merge_request_does_not_wait_for_other_reads_of_the_repo() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let clash = fx.open(&bob, "clash").await;
    let (_fork, forked) = open_from_fork(&fx).await;

    let _slow_read = fx.ctx.open_mirror_read(&fx.resolved).await.unwrap();
    let (clash, first, second) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(
            fx.view(clash, &bob),
            fx.view(forked.number, &bob),
            fx.view(forked.number, &bob)
        )
    })
    .await
    .expect("a view waited for another read");
    assert_eq!(clash["mergeability"]["conflicts"], json!(["shared.txt"]));
    for view in [first, second] {
        assert_eq!(view["mergeability"]["conflicts"], json!([]));
        assert_eq!(view["head_sha"], fx.tips["topic-merge"].as_str());
    }
}

/// Every view of a merge request from a fork runs under a shared lock, so
/// several at once must neither fail one another nor leave a ref behind.
#[tokio::test]
async fn a_merge_request_from_a_fork_follows_a_rewritten_branch_without_writing_refs() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let (fork, mr) = open_from_fork(&fx).await;
    let mirror = fx.ctx.open_mirror_read(&fx.resolved).await.unwrap();
    let refs = git(&mirror.path, &["for-each-ref"]).await;
    let probe = || mrs::diff(&fx.ctx, &fx.resolved, &mirror.path, &mr, u64::MAX);
    assert_eq!(probe().await.unwrap().head_sha.as_ref(), Some(&fx.tips["topic-merge"]));

    git(fx.work.path(), &["checkout", "-q", "topic-merge"]).await;
    git(fx.work.path(), &["reset", "-q", "--hard", "main~1"]).await;
    let rewritten = fx.work.commit(&[("shared.txt", "rewritten\n")], "rewritten").await;
    fx.work.push(&fork, "refs/heads/main").await;

    for diff in futures::future::join_all((0..8).map(|_| probe())).await {
        let diff = diff.unwrap();
        assert_eq!(diff.head_sha.as_ref(), Some(&rewritten));
        assert!(diff.diff.contains("rewritten"), "{}", diff.diff);
    }
    let conflicts = mrs::conflicts(&fx.ctx, &fx.resolved, &mirror.path, &mr).await.unwrap();
    assert_eq!(conflicts, Some(vec!["shared.txt".to_string()]));
    assert_eq!(git(&mirror.path, &["for-each-ref"]).await, refs);
}

/// A stored review or comment that still decrypts but can't be parsed leaves
/// the rest readable and is counted; the merge, which decides on the reviews,
/// still refuses.
#[tokio::test]
async fn a_damaged_comment_and_review_are_counted_not_fatal_to_the_view() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let alice = fx.token("alice", MERGE).await;
    let number = fx.open(&bob, "topic-ff").await;
    let merge = format!("/_api/v1/repos/:uid/merges/{number}");
    let head = fx.view(number, &bob).await["head_sha"].clone();
    for (route, sent) in [
        ("comments", json!({"body": "one"})),
        ("reviews", json!({"verdict": "approved", "head_sha": head})),
    ] {
        // Not `bob`: nobody may approve their own merge request.
        let page = fx.post(&format!("{merge}/{route}"), &alice, sent).await;
        assert!(page.status.is_success(), "{route}: {}", page.body);
        damage(&fx, &format!("repos/{}/merges/{number}/{route}", fx.repo)).await;
    }

    let view = fx.view(number, &bob).await;
    assert_eq!(view["unreadable"], 2, "{view}");
    assert_eq!(view["comments"], json!([]));
    assert_eq!(view["reviews"]["items"], json!([]));

    let page = fx
        .post(&format!("{merge}/merge"), &alice, json!({"strategy": "merge"}))
        .await;
    assert!(page.status.is_server_error(), "{} {}", page.status, page.body);
}

/// Gives the one record under `prefix` a `created_at` of the wrong type.
async fn damage(fx: &Fixture, prefix: &str) {
    let records = s3db::Collection::new_owned(prefix.to_string());
    let backend = fx.ctx.backend();
    let name = records.list_names(backend.as_ref()).await.unwrap().remove(0);
    let (record, etag) = records
        .get::<Value>(backend.as_ref(), &fx.ctx.cipher, &name)
        .await
        .unwrap();
    let mut record = record.unwrap();
    record["created_at"] = json!(5);
    let _ = records
        .put(backend.as_ref(), &fx.ctx.cipher, &name, &record, etag.as_deref())
        .await
        .unwrap();
}

/// Comments that together are over the response cap: the view answers with the
/// ones that fit and the comment list pages through all of them.
#[tokio::test]
async fn a_thread_over_the_response_cap_is_viewed_cut_and_listed_whole() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let number = fx.open(&bob, "topic-ff").await;
    let comments = format!("/_api/v1/repos/:uid/merges/{number}/comments");
    let sent: Vec<String> = (0..25).map(|n| format!("{n:02}{}", "c".repeat(60_000))).collect();
    for body in &sent {
        let page = fx.post(&comments, &bob, json!({"body": body})).await;
        assert!(page.status.is_success(), "{}", page.body);
    }

    let view = fx.view(number, &bob).await;
    let shown = view["comments"].as_array().unwrap();
    assert!((10..25).contains(&shown.len()), "{}", shown.len());
    assert_eq!(shown[0]["body"], sent[0].as_str());
    assert_eq!(view["comments_total"], 25);

    let mut listed = Vec::new();
    let mut uri = comments.clone();
    loop {
        let page = fx.call(Method::GET, &uri, &bob, None, None).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let page = body(&page);
        assert_eq!(page["unreadable"], 0);
        listed.extend(page["items"].as_array().unwrap().iter().cloned());
        let Some(cursor) = page["next_cursor"].as_str() else {
            break;
        };
        uri = format!("{comments}?cursor={cursor}");
    }
    let bodies: Vec<&str> = listed.iter().map(|c| c["body"].as_str().unwrap()).collect();
    assert_eq!(bodies, sent);
    assert_eq!(listed[0], shown[0], "the view and the list show a comment alike");
}

#[tokio::test]
async fn merge_request_comments_are_paged_like_every_other_list() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let number = fx.open(&bob, "topic-ff").await;
    let other = fx.open(&bob, "topic-merge").await;
    let at = |number: u64, query: &str| format!("/_api/v1/repos/:uid/merges/{number}/comments{query}");
    let mut added = Vec::new();
    for text in ["one", "two", "three"] {
        added.push(body(&fx.post(&at(number, ""), &bob, json!({"body": text})).await));
    }

    let first = body(&fx.call(Method::GET, &at(number, "?limit=2"), &bob, None, None).await);
    assert_eq!(first["items"].as_array().unwrap().len(), 2);
    assert_eq!(first["items"][0]["body"], "one");
    let cursor = first["next_cursor"].as_str().unwrap();
    let rest = format!("?limit=2&cursor={cursor}");
    let second = body(&fx.call(Method::GET, &at(number, &rest), &bob, None, None).await);
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    assert_eq!(second["items"][0]["body"], "three");
    assert_eq!(second["next_cursor"], Value::Null);

    let whole = fx.view(number, &bob).await;
    assert_eq!(whole["comments"], Value::from(added), "as adding each one answered it");
    assert_eq!(whole["comments_total"], 3);

    let confined = fx.token_for("bob", READ, &["src"]).await;
    let carol = fx.token("carol", READ).await;
    for (uri, bearer, expected) in [
        (at(other, &rest), &bob, "invalid_cursor"),
        (at(number, "?limit=0"), &bob, "invalid_parameter"),
        (at(99, ""), &bob, "not_found"),
        (at(number, &rest), &carol, "invalid_cursor"),
        (at(number, ""), &confined, "forbidden"),
    ] {
        let page = fx.call(Method::GET, &uri, bearer, None, None).await;
        assert_eq!(code(&page), expected, "{uri}: {}", page.body);
    }
    damage(&fx, &format!("repos/{}/merges/{number}/comments", fx.repo)).await;
    let page = body(&fx.call(Method::GET, &at(number, ""), &bob, None, None).await);
    assert_eq!(page["unreadable"], 1);
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    // Counted on every page, not only on the one it would be in.
    let mut uri = at(number, "?limit=1");
    for last in [false, true] {
        let page = body(&fx.call(Method::GET, &uri, &bob, None, None).await);
        assert_eq!(page["unreadable"], 1, "{page}");
        assert_eq!(page["items"].as_array().unwrap().len(), 1, "{page}");
        assert_eq!(page["next_cursor"].is_null(), last, "{page}");
        uri = at(
            number,
            &format!("?limit=1&cursor={}", page["next_cursor"].as_str().unwrap_or_default()),
        );
    }
}

/// Every page of `uri`, none of which may count a damaged record.
async fn every_item(fx: &Fixture, uri: &str, bearer: &str) -> Vec<Value> {
    let mut listed = Vec::new();
    let mut next = uri.to_string();
    loop {
        let page = fx.get(&next, bearer).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let page = body(&page);
        assert_eq!(page["unreadable"], 0);
        listed.extend(page["items"].as_array().unwrap().iter().cloned());
        let Some(cursor) = page["next_cursor"].as_str() else {
            return listed;
        };
        next = format!("{uri}?cursor={cursor}");
    }
}

fn bodies(items: &[Value]) -> Vec<&str> {
    items.iter().map(|item| item["body"].as_str().unwrap()).collect()
}

/// 25 bodies of 60 kB, 1.5 MB in all: more than one answer holds.
fn long_bodies() -> Vec<String> {
    (0..25).map(|n| format!("{n:02}{}", "c".repeat(60_000))).collect()
}

#[tokio::test]
async fn reviews_over_the_response_cap_are_viewed_cut_and_listed_whole() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let alice = fx.token("alice", WRITE).await;
    let number = fx.open(&bob, "topic-ff").await;
    let reviews = format!("/_api/v1/repos/:uid/merges/{number}/reviews");
    let head = fx.view(number, &bob).await["head_sha"].clone();
    let sent = long_bodies();
    for text in &sent {
        let review = json!({"verdict": "commented", "head_sha": head, "body": text});
        let page = fx.post(&reviews, &alice, review).await;
        assert!(page.status.is_success(), "{}", page.body);
    }

    let view = fx.view(number, &bob).await;
    let shown = view["reviews"]["items"].as_array().unwrap();
    assert!((10..25).contains(&shown.len()), "{}", shown.len());
    assert_eq!(shown[0]["body"], sent[0].as_str());
    assert_eq!(view["reviews_total"], 25);

    let listed = every_item(&fx, &reviews, &bob).await;
    assert_eq!(bodies(&listed), sent);
    assert_eq!(listed[0], shown[0], "the view and the list show a review alike");
}

/// Neither thread may take the whole answer from the other.
#[tokio::test]
async fn long_reviews_and_comments_share_the_view() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let alice = fx.token("alice", WRITE).await;
    let number = fx.open(&bob, "topic-ff").await;
    let mr = format!("/_api/v1/repos/:uid/merges/{number}");
    let head = fx.view(number, &bob).await["head_sha"].clone();
    for text in long_bodies() {
        let review = json!({"verdict": "commented", "head_sha": head, "body": text});
        fx.post(&format!("{mr}/reviews"), &alice, review).await;
        fx.post(&format!("{mr}/comments"), &alice, json!({"body": text})).await;
    }

    let view = fx.view(number, &bob).await;

    for shown in [&view["reviews"]["items"], &view["comments"]] {
        let shown = shown.as_array().unwrap().len();
        assert!((5..12).contains(&shown), "{shown}");
    }
    assert_eq!(
        (&view["reviews_total"], &view["comments_total"]),
        (&json!(25), &json!(25))
    );
}

#[tokio::test]
async fn merge_request_reviews_are_paged_like_every_other_list() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let alice = fx.token("alice", WRITE).await;
    let number = fx.open(&bob, "topic-ff").await;
    let other = fx.open(&bob, "topic-merge").await;
    let at = |number: u64, query: &str| format!("/_api/v1/repos/:uid/merges/{number}/reviews{query}");
    let head = fx.view(number, &bob).await["head_sha"].clone();
    for (verdict, text) in [
        ("commented", "one"),
        ("changes_requested", "two"),
        ("approved", "three"),
    ] {
        let review = json!({"verdict": verdict, "head_sha": head, "body": text});
        let page = fx.post(&at(number, ""), &alice, review).await;
        assert!(page.status.is_success(), "{}", page.body);
    }

    let first = body(&fx.get(&at(number, "?limit=2"), &bob).await);
    assert_eq!(bodies(first["items"].as_array().unwrap()), ["one", "two"]);
    assert_eq!(first["items"][0]["current"], true);
    let cursor = first["next_cursor"].as_str().unwrap();
    let rest = format!("?limit=2&cursor={cursor}");
    let second = body(&fx.get(&at(number, &rest), &bob).await);
    assert_eq!(bodies(second["items"].as_array().unwrap()), ["three"]);
    assert_eq!(second["next_cursor"], Value::Null);

    let whole = fx.view(number, &bob).await;
    assert_eq!(whole["reviews"]["items"].as_array().unwrap().len(), 3);
    assert_eq!(whole["reviews_total"], 3);

    let confined = fx.token_for("bob", READ, &["src"]).await;
    let carol = fx.token("carol", READ).await;
    let comments = format!("/_api/v1/repos/:uid/merges/{number}/comments?cursor={cursor}");
    for (uri, bearer, expected) in [
        (at(other, &rest), &bob, "invalid_cursor"),
        (comments, &bob, "invalid_cursor"),
        (at(number, "?limit=0"), &bob, "invalid_parameter"),
        (at(99, ""), &bob, "not_found"),
        (at(number, &rest), &carol, "invalid_cursor"),
        (at(number, ""), &confined, "forbidden"),
    ] {
        let page = fx.get(&uri, bearer).await;
        assert_eq!(code(&page), expected, "{uri}: {}", page.body);
    }
    damage(&fx, &format!("repos/{}/merges/{number}/reviews", fx.repo)).await;
    let page = body(&fx.get(&at(number, ""), &bob).await);
    assert_eq!(page["unreadable"], 1);
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
}

impl Fixture {
    async fn diff(&self, number: u64, query: &str, bearer: &str) -> Page {
        let uri = format!("/_api/v1/repos/:uid/merges/{number}/diff{query}");
        self.call(Method::GET, &uri, bearer, None, None).await
    }
}

fn paths(diff: &Value) -> Vec<&str> {
    let files = diff["files"].as_array().unwrap();
    files.iter().map(|f| f["path"].as_str().unwrap()).collect()
}

/// `main` moved on after every topic was cut, which a comparison of the two
/// trees would show as undone by the merge request.
#[tokio::test]
async fn a_merge_request_diff_starts_at_the_merge_base_and_works_for_a_fork() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let own = fx.open(&bob, "topic-ff").await;
    let (_fork, forked) = open_from_fork(&fx).await;
    let base = git(fx.work.path(), &["merge-base", "main", "topic-ff"]).await;

    for (number, topic) in [(own, "topic-ff"), (forked.number, "topic-merge")] {
        let page = fx.diff(number, "", &bob).await;
        assert_eq!(page.status, StatusCode::OK, "{topic}: {}", page.body);
        let diff = body(&page);
        assert_eq!(diff["base"], base.trim(), "{topic}");
        assert_eq!(diff["revision"], fx.tips[topic].as_str());
        assert_eq!(paths(&diff), [format!("{topic}.txt")]);
        assert!(diff["patch"].as_str().unwrap().contains("+new\n"), "{diff}");
        assert_eq!(diff["truncated"], false);
    }

    let narrowed = body(&fx.diff(own, "?path=shared.txt", &bob).await);
    assert_eq!(narrowed["path"], "shared.txt");
    assert_eq!(paths(&narrowed), [""; 0]);

    let confined = fx.token_for("bob", READ, &["src"]).await;
    for (number, query, bearer, expected) in [
        (99, "", &bob, "not_found"),
        (own, "?path=../x", &bob, "invalid_parameter"),
        (own, "", &confined, "forbidden"),
    ] {
        let page = fx.diff(number, query, bearer).await;
        assert_eq!(code(&page), expected, "{number}{query}: {}", page.body);
    }
}

#[tokio::test]
async fn the_diff_of_a_merged_merge_request_is_what_it_landed() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", MERGE).await;
    let number = fx.open(&bob, "topic-merge").await;
    let merge = format!("/_api/v1/repos/:uid/merges/{number}/merge");
    let page = fx.post(&merge, &bob, json!({"delete_source_branch": true})).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    let diff = body(&fx.diff(number, "", &bob).await);

    assert_eq!(diff["revision"], body(&page)["merge_commit_sha"]);
    assert_eq!(diff["base"], fx.tips["main"].as_str());
    assert_eq!(paths(&diff), ["topic-merge.txt"]);
}

#[tokio::test]
async fn a_merge_request_with_nothing_to_compare_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", READ).await;
    let (fork, mr) = open_from_fork(&fx).await;

    git(fx.work.path(), &["checkout", "-q", "--orphan", "unrelated"]).await;
    fx.work.commit(&[("other.txt", "x\n")], "unrelated").await;
    git(fx.work.path(), &["branch", "-f", "topic-merge", "unrelated"]).await;
    fx.work.push(&fork, "refs/heads/main").await;
    let page = fx.diff(mr.number, "", &bob).await;
    assert_eq!(code(&page), "not_found", "{}", page.body);
    assert!(page.body.contains("no commit in common"), "{}", page.body);

    gitquarry_core::domain::repo::delete(&fx.ctx, &fork, "bob/proj")
        .await
        .unwrap();
    let page = fx.diff(mr.number, "", &bob).await;
    assert_eq!(code(&page), "not_found", "{}", page.body);
    assert!(page.body.contains("source branch"), "{}", page.body);
}

/// A description nobody typed is cut to the limit instead of refusing the
/// merge request, and never inside a character (#1070).
#[tokio::test]
async fn a_description_taken_from_an_oversize_commit_body_is_cut_to_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    git(fx.work.path(), &["checkout", "-q", "-b", "long", "main"]).await;
    // One ASCII byte first, so the 64 KiB mark falls inside a two-byte "é".
    let message = format!("subject\n\na{}", "é".repeat(40_000));
    fx.work.commit(&[("long.txt", "x\n")], &message).await;
    fx.work.push(&fx.resolved, "refs/heads/main").await;

    let page = fx
        .post(
            "/_api/v1/repos/:uid/merges",
            &bob,
            json!({"source_branch": "long", "target_branch": "main"}),
        )
        .await;

    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let description = body(&page)["description"].as_str().unwrap().to_string();
    assert_eq!(description, format!("a{}", "é".repeat(32_767)));
}

/// A description already over the limit used to block every other edit
/// (#1070).
#[tokio::test]
async fn an_oversize_description_left_as_it_is_does_not_block_an_edit() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let long = "x".repeat(64 * 1024 + 1);
    let new = mrs::NewMergeRequest {
        source_repo: &fx.repo,
        source_branch: "topic-merge",
        target_branch: "main",
        title: "Long",
        description: &long,
        author: "bob",
    };
    let number = mrs::create(&fx.ctx, &fx.resolved, new, Locale::En)
        .await
        .unwrap()
        .number;
    let uri = format!("/_api/v1/repos/:uid/merges/{number}");
    let patch = |body: Value| fx.call(Method::PATCH, &uri, &bob, Some(body), None);

    let page = patch(json!({"title": "Renamed"})).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = patch(json!({"title": "Again", "description": long})).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = patch(json!({"description": format!("{long}y")})).await;
    assert_eq!(code(&page), "invalid_parameter", "{}", page.body);
}

#[tokio::test]
async fn the_audit_log_names_a_merge_request_with_a_bang() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", MERGE).await;
    let number = fx.open(&bob, "topic-merge").await;
    let mr = format!("/_api/v1/repos/:uid/merges/{number}");
    let page = fx.post(&format!("{mr}/comments"), &bob, json!({"body": "lgtm"})).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let page = fx
        .post(&format!("{mr}/merge"), &bob, json!({"strategy": "merge"}))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    let mut entries: Vec<(String, String)> =
        gitquarry_core::storage::audit::list_recent(&fx.ctx.backend(), &fx.ctx.cipher)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.action.starts_with("merge_request."))
            .map(|e| (e.action, e.target))
            .collect();
    entries.sort();
    let target = format!("alice/proj!{number}");
    let expected = ["merge_request.comment", "merge_request.create", "merge_request.merge"]
        .map(|action| (action.to_string(), target.clone()));
    assert_eq!(entries, expected);
}

/// Everything stored about merge request `number`, to tell whether a refused
/// request changed any of it.
async fn stored(fx: &Fixture, number: u64) -> String {
    let mr = mrs::get(&fx.ctx, &fx.resolved, number).await.unwrap().unwrap();
    let comments = mrs::list_comments(&fx.ctx, &fx.resolved, number).await.unwrap();
    let reviews = mrs::list_reviews(&fx.ctx, &fx.resolved, number).await.unwrap();
    format!(
        "{} {} {:?} draft={} comments={} reviews={}",
        mr.title,
        mr.description,
        mr.status,
        mr.is_draft,
        comments.len(),
        reviews.len()
    )
}

/// An archived repo is read-only for its merge requests as it is for a push
/// (#1167): whatever is asked, dry run included, is refused with `forbidden`.
#[tokio::test]
async fn an_archived_repo_takes_no_merge_request_change() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", MERGE).await;
    let open = fx.open(&bob, "topic-ff").await;
    let closed = fx.open(&bob, "topic-merge").await;
    let draft = fx.open(&bob, "topic-squash").await;
    for (number, action) in [(closed, "close"), (draft, "draft")] {
        let uri = format!("/_api/v1/repos/:uid/merges/{number}/{action}");
        assert_eq!(fx.post(&uri, &bob, json!({})).await.status, StatusCode::OK);
    }
    let keyed = format!("/_api/v1/repos/:uid/merges/{open}/comments");
    let said = Some(json!({"body": "before"}));
    let first = fx.call(Method::POST, &keyed, &bob, said.clone(), Some("said")).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.body);
    gitquarry_test_support::set_archived(&fx.ctx, &fx.resolved, true).await;

    let mr = |number: u64, tail: &str| format!("/_api/v1/repos/:uid/merges/{number}{tail}");
    let new = json!({"source_branch": "topic-rebase", "target_branch": "main", "title": "New"});
    let review = json!({"verdict": "commented", "body": "ok", "head_sha": fx.tips["topic-ff"]});
    // The merge goes last: before the fix it would change what the rest act on.
    let requests = [
        (Method::POST, "/_api/v1/repos/:uid/merges".to_string(), new),
        (Method::POST, mr(open, "/comments"), json!({"body": "hi"})),
        (Method::POST, mr(open, "/reviews"), review),
        (Method::PATCH, mr(open, ""), json!({"title": "Renamed"})),
        (Method::POST, mr(closed, "/reopen"), json!({})),
        (Method::POST, mr(draft, "/ready"), json!({})),
        (Method::POST, mr(open, "/draft"), json!({})),
        (Method::POST, mr(open, "/ready"), json!({})),
        (Method::POST, mr(closed, "/close"), json!({})),
        (Method::POST, mr(open, "/merge"), json!({})),
    ];
    let mut before = Vec::new();
    for number in [open, closed, draft] {
        before.push(stored(&fx, number).await);
    }
    let main = fx.branch("main").await;
    let mut accepted = Vec::new();
    for dry_run in ["?dry_run=true", ""] {
        for (method, uri, body) in &requests {
            let uri = format!("{uri}{dry_run}");
            let page = fx.call(method.clone(), &uri, &bob, Some(body.clone()), None).await;
            if page.status != StatusCode::FORBIDDEN {
                accepted.push(format!("{method} {uri}: {}", page.status));
                continue;
            }
            assert_eq!(code(&page), "forbidden", "{uri}: {}", page.body);
            assert!(page.body.contains("archived"), "{uri}: {}", page.body);
        }
    }
    assert!(accepted.is_empty(), "not refused: {accepted:?}");
    let mut after = Vec::new();
    for number in [open, closed, draft] {
        after.push(stored(&fx, number).await);
    }
    assert_eq!(after, before);
    assert_eq!(fx.branch("main").await, main);

    let replayed = fx.call(Method::POST, &keyed, &bob, said, Some("said")).await;
    assert_eq!(replayed.status, StatusCode::CREATED, "{}", replayed.body);
    let view = fx.view(open, &bob).await;
    assert_eq!(view["can_merge"], false, "{view}");

    gitquarry_test_support::set_archived(&fx.ctx, &fx.resolved, false).await;
    let page = fx.post(&mr(open, "/merge"), &bob, json!({})).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
}

/// The API's gate may have read the config before the repo was archived, and
/// federation and the mirrors never go through it: the domain refuses too.
#[tokio::test]
async fn the_domain_refuses_merge_request_changes_on_an_archived_repo() {
    use gitquarry_core::storage::merge_requests::{MrStatus, ReviewVerdict};
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let number = fx.open(&bob, "topic-ff").await;
    let (ctx, repo) = (&fx.ctx, &fx.resolved);
    let (id, _) = mrs::add_comment(ctx, repo, number, "bob", "first", Locale::En)
        .await
        .unwrap();
    let before = stored(&fx, number).await;
    gitquarry_test_support::set_archived(ctx, repo, true).await;
    let (author, _etag) = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, "bob")
        .await
        .unwrap();
    let author = author.unwrap();

    let new = mrs::NewMergeRequest {
        source_repo: &repo.uid,
        source_branch: "topic-rebase",
        target_branch: "main",
        title: "New",
        description: "d",
        author: "bob",
    };
    let review = mrs::NewReview {
        author: "carol",
        verdict: ReviewVerdict::Approved,
        body: "",
        seen_head: Some(&fx.tips["topic-ff"]),
    };
    let edit = mrs::MrMetadataEdit {
        title: "Renamed",
        description: "",
        labels_csv: "",
        assignees_csv: "",
        reviewers_csv: "",
        milestone: None,
    };
    let strategy = gitquarry_core::storage::merge_requests::MergeStrategy::Merge;
    let en = Locale::En;
    let results = [
        ("create", mrs::create(ctx, repo, new, en).await.err()),
        (
            "comment",
            mrs::add_comment(ctx, repo, number, "bob", "hi", en).await.err(),
        ),
        (
            "comment edit",
            mrs::edit_comment(ctx, repo, number, &id, &author, "changed", en)
                .await
                .err(),
        ),
        (
            "comment delete",
            mrs::delete_comment(ctx, repo, number, &id, &author, false, en)
                .await
                .err(),
        ),
        ("review", mrs::add_review(ctx, repo, number, review, en).await.err()),
        (
            "edit",
            mrs::edit_metadata(ctx, repo, number, edit, "bob", en).await.err(),
        ),
        ("close", mrs::close(ctx, repo, number, None, en).await.err()),
        ("reopen", mrs::reopen(ctx, repo, number, None, en).await.err()),
        ("draft", mrs::mark_draft(ctx, repo, number, en).await.err()),
        ("ready", mrs::mark_ready(ctx, repo, number, en).await.err()),
        ("merge", mrs::merge(ctx, repo, number, "bob", strategy, en).await.err()),
        (
            "merged elsewhere",
            mrs::mark_merged_externally(ctx, repo, number, &fx.tips["topic-ff"], None)
                .await
                .err(),
        ),
    ];
    let accepted: Vec<_> = results
        .iter()
        .filter(|(_, err)| !err.as_ref().is_some_and(|e| e.to_string().contains("archiv")))
        .collect();
    assert!(accepted.is_empty(), "not refused: {accepted:?}");
    assert_eq!(stored(&fx, number).await, before);
    let mr = mrs::get(ctx, repo, number).await.unwrap().unwrap();
    assert_eq!(mr.status, MrStatus::Open);
}
