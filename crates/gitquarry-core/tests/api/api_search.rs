//! `GET /_api/v1/search` as a client sees it, through `api::router`: repos,
//! merge requests and indexed commits found across the repos a token names,
//! code through the per-repo search, every hit filtered by what the token
//! may read, and the scan bounded per request.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::limits::MAX_SEARCH_REPOS;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::merge_requests::{self, MergeRequestMeta, MrStatus};
use gitquarry_core::storage::search_index::{self, IndexedCommit, SearchIndex};
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Work, account, send};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

struct Env {
    ctx: Arc<AppContext>,
    alice: Uid,
}

impl Env {
    async fn new(dir: &Path) -> Env {
        let ctx = Arc::new(gitquarry_test_support::ctx(dir));
        let alice = account(&ctx, "alice", None).await.uid;
        account(&ctx, "bob", None).await;
        Env { ctx, alice }
    }

    async fn repo(&self, full_name: &str, description: &str) -> ResolvedRepo {
        gitquarry_core::domain::repo::create(
            &self.ctx,
            full_name,
            None,
            None,
            Some(description.to_string()),
            Visibility::Private,
        )
        .await
        .unwrap()
        .unwrap()
    }

    async fn merge_request(&self, repo: &Uid, number: u64, title: &str, status: MrStatus) {
        let mr = MergeRequestMeta {
            number,
            title: title.to_string(),
            status,
            source_repo: repo.clone(),
            source_branch: "topic".to_string(),
            target_branch: "main".to_string(),
            author: "alice".to_string(),
            ..MergeRequestMeta::default()
        };
        let _ = merge_requests::put_merge_request(self.ctx.backend().as_ref(), &self.ctx.cipher, repo, &mr, None)
            .await
            .unwrap();
    }

    async fn index(&self, repo: &Uid, subjects: &[&str]) {
        let index = SearchIndex {
            last_indexed_sha: Some("a".repeat(40)),
            files: vec!["README.md".to_string()],
            commits: subjects
                .iter()
                .enumerate()
                .map(|(i, subject)| IndexedCommit {
                    sha: format!("{i:040x}"),
                    subject: subject.to_string(),
                })
                .collect(),
        };
        let _ = search_index::put_search_index(self.ctx.backend().as_ref(), &self.ctx.cipher, repo, &index, None)
            .await
            .unwrap();
    }

    /// An API token of alice's with `scopes` over `repos`, confined to
    /// `paths` in the repos that map names.
    async fn token(&self, scopes: &[ApiScope], repos: &[&Uid], paths: BTreeMap<Uid, BTreeSet<String>>) -> String {
        let grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            paths,
            ..ApiGrant::default()
        };
        let repos = repos.iter().map(|uid| ((*uid).clone(), Permission::Owner)).collect();
        let secret = domain::pat::create_api(&self.ctx, &self.alice, "agent", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap()
            .1;
        format!("Bearer {secret}")
    }

    async fn reader(&self, repos: &[&Uid]) -> String {
        self.token(&[ApiScope::RepoRead], repos, BTreeMap::new()).await
    }

    async fn call(&self, uri: &str, bearer: &str) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let request = Request::builder()
            .uri(uri)
            .header(header::HOST, "gq.example:8080")
            .header(header::AUTHORIZATION, bearer)
            .body(Body::empty())
            .unwrap();
        send(&app, request).await
    }

    async fn get(&self, uri: &str, bearer: &str) -> Value {
        let page = self.call(uri, bearer).await;
        assert_eq!(page.status, StatusCode::OK, "{uri}: {}", page.body);
        serde_json::from_str(&page.body).unwrap()
    }

    async fn error(&self, uri: &str, bearer: &str, status: StatusCode) -> Value {
        let page = self.call(uri, bearer).await;
        assert_eq!(page.status, status, "{uri}: {}", page.body);
        serde_json::from_str(&page.body).unwrap()
    }
}

fn items(body: &Value) -> &[Value] {
    body["items"].as_array().unwrap()
}

fn names(body: &Value) -> BTreeSet<String> {
    items(body)
        .iter()
        .map(|item| item["full_name"].as_str().unwrap().to_string())
        .collect()
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| n.to_string()).collect()
}

#[tokio::test]
async fn repos_merge_requests_and_commits_are_found_in_the_readable_repos() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let tools = env.repo("alice/tools", "a Needle sharpener").await.uid;
    let needle = env.repo("alice/needle", "plain").await.uid;
    let other = env.repo("alice/other", "nothing here").await.uid;
    env.merge_request(&tools, 1, "Fix the NEEDLE parser", MrStatus::Open)
        .await;
    env.merge_request(&tools, 2, "Unrelated", MrStatus::Closed).await;
    env.merge_request(&tools, 3, "needle docs", MrStatus::Merged).await;
    env.index(&other, &["add needle support", "first"]).await;
    let bearer = env.reader(&[&tools, &needle, &other]).await;

    let repos = env.get("/_api/v1/search?type=repos&q=needle", &bearer).await;
    assert_eq!(repos["type"], "repos");
    assert_eq!(repos["query"], "needle");
    assert_eq!(names(&repos), set(&["alice/tools", "alice/needle"]));
    let tools_hit = items(&repos)
        .iter()
        .find(|item| item["full_name"] == "alice/tools")
        .unwrap();
    assert_eq!(tools_hit["uid"], tools.as_str());
    assert_eq!(
        tools_hit["url"],
        format!("http://gq.example:8080/_api/v1/repos/{tools}")
    );
    assert_eq!(tools_hit["permission"], "reporter");
    assert_eq!(tools_hit["can"], serde_json::json!(["read"]));
    assert!(repos["next_cursor"].is_null());
    assert_eq!(repos["budget_exhausted"], false);

    let open = env.get("/_api/v1/search?type=merges&q=needle", &bearer).await;
    let numbers: Vec<u64> = items(&open).iter().map(|mr| mr["number"].as_u64().unwrap()).collect();
    assert_eq!(numbers, [1]);
    let hit = &items(&open)[0];
    assert_eq!(hit["uid"], 1);
    assert_eq!(
        hit["url"],
        format!("http://gq.example:8080/_api/v1/repos/{tools}/merges/1")
    );
    assert_eq!(hit["repo"]["uid"], tools.as_str());
    assert_eq!(hit["repo"]["full_name"], "alice/tools");
    let all = env
        .get("/_api/v1/search?type=merges&q=needle&status=all", &bearer)
        .await;
    let numbers: Vec<u64> = items(&all).iter().map(|mr| mr["number"].as_u64().unwrap()).collect();
    assert_eq!(numbers, [3, 1]);
    let by_number = env
        .get("/_api/v1/search?type=merges&q=%232&status=closed", &bearer)
        .await;
    assert_eq!(items(&by_number).len(), 1);
    assert_eq!(items(&by_number)[0]["title"], "Unrelated");

    let commits = env.get("/_api/v1/search?type=commits&q=NEEDLE", &bearer).await;
    assert_eq!(items(&commits).len(), 1);
    assert_eq!(items(&commits)[0]["subject"], "add needle support");
    assert_eq!(items(&commits)[0]["repo"]["uid"], other.as_str());
    assert_eq!(items(&commits)[0]["sha"], format!("{:040x}", 0));
}

#[tokio::test]
async fn a_repo_the_token_cannot_read_never_shows() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let own = env.repo("alice/needle-own", "mine").await.uid;
    // Named by alice's token, but alice has no permission on bob's private
    // repo, so the token reads nothing there.
    let foreign = env.repo("bob/needle-secret", "needle").await.uid;
    env.merge_request(&foreign, 1, "needle in bob's repo", MrStatus::Open)
        .await;
    env.index(&foreign, &["needle commit"]).await;
    let unnamed = env.repo("bob/needle-public", "needle").await.uid;
    env.merge_request(&unnamed, 1, "needle elsewhere", MrStatus::Open).await;
    let bearer = env.reader(&[&own, &foreign]).await;

    let repos = env.get("/_api/v1/search?type=repos&q=needle", &bearer).await;
    assert_eq!(names(&repos), set(&["alice/needle-own"]));
    for kind in ["merges", "commits"] {
        let body = env.get(&format!("/_api/v1/search?type={kind}&q=needle"), &bearer).await;
        assert!(items(&body).is_empty(), "{kind}: {body}");
        assert!(body["next_cursor"].is_null(), "{kind}: {body}");
    }
}

#[tokio::test]
async fn a_path_limited_token_sees_its_repos_but_not_their_merges_or_commits() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let confined = env.repo("alice/needle-a", "a").await.uid;
    let whole = env.repo("alice/needle-b", "b").await.uid;
    for uid in [&confined, &whole] {
        env.merge_request(uid, 1, "needle change", MrStatus::Open).await;
        env.index(uid, &["needle commit"]).await;
    }
    let paths = BTreeMap::from([(confined.clone(), BTreeSet::from(["docs".to_string()]))]);
    let bearer = env.token(&[ApiScope::RepoRead], &[&confined, &whole], paths).await;

    let repos = env.get("/_api/v1/search?type=repos&q=needle", &bearer).await;
    assert_eq!(names(&repos), set(&["alice/needle-a", "alice/needle-b"]));
    for kind in ["merges", "commits"] {
        let body = env.get(&format!("/_api/v1/search?type={kind}&q=needle"), &bearer).await;
        let repos: Vec<&str> = items(&body)
            .iter()
            .map(|hit| hit["repo"]["uid"].as_str().unwrap())
            .collect();
        assert_eq!(repos, [whole.as_str()], "{kind}");
        let narrowed = env
            .error(
                &format!("/_api/v1/search?type={kind}&q=needle&repo={confined}"),
                &bearer,
                StatusCode::FORBIDDEN,
            )
            .await;
        assert_eq!(narrowed["code"], "forbidden");
    }
}

#[tokio::test]
async fn pages_follow_the_cursor_across_and_within_repos() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let mut uids = Vec::new();
    for name in ["alice/needle-1", "alice/needle-2", "alice/needle-3"] {
        uids.push(env.repo(name, "x").await.uid);
    }
    for number in 1..=3 {
        env.merge_request(&uids[0], number, &format!("needle {number}"), MrStatus::Open)
            .await;
    }
    let named: Vec<&Uid> = uids.iter().collect();
    let bearer = env.reader(&named).await;

    let mut seen = BTreeSet::new();
    let mut uri = "/_api/v1/search?type=repos&q=needle&limit=1".to_string();
    loop {
        let body = env.get(&uri, &bearer).await;
        assert!(items(&body).len() <= 1);
        seen.extend(names(&body));
        match body["next_cursor"].as_str() {
            Some(cursor) => uri = format!("/_api/v1/search?type=repos&q=needle&limit=1&cursor={cursor}"),
            None => break,
        }
    }
    assert_eq!(seen, set(&["alice/needle-1", "alice/needle-2", "alice/needle-3"]));

    let narrowed = format!("/_api/v1/search?type=merges&q=needle&repo={}&limit=2", uids[0]);
    let first = env.get(&narrowed, &bearer).await;
    let numbers: Vec<u64> = items(&first).iter().map(|mr| mr["number"].as_u64().unwrap()).collect();
    assert_eq!(numbers, [3, 2]);
    let cursor = first["next_cursor"].as_str().unwrap();
    let second = env.get(&format!("{narrowed}&cursor={cursor}"), &bearer).await;
    let numbers: Vec<u64> = items(&second).iter().map(|mr| mr["number"].as_u64().unwrap()).collect();
    assert_eq!(numbers, [1]);
    assert!(second["next_cursor"].is_null());

    let other_query = env
        .error(
            &format!("/_api/v1/search?type=merges&q=other&repo={}&cursor={cursor}", uids[0]),
            &bearer,
            StatusCode::BAD_REQUEST,
        )
        .await;
    assert_eq!(other_query["code"], "invalid_cursor");
}

#[tokio::test]
async fn a_malformed_query_is_invalid_parameter() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let uid = env.repo("alice/proj", "x").await.uid;
    let bearer = env.reader(&[&uid]).await;
    let long = "a".repeat(256);
    for query in [
        "type=repos".to_string(),
        "type=repos&q=".to_string(),
        "type=repos&q=-x".to_string(),
        "type=repos&q=a%01b".to_string(),
        format!("type=repos&q={long}"),
        "q=proj".to_string(),
        "type=everything&q=proj".to_string(),
        "type=merges&q=proj&status=draft".to_string(),
        "type=repos&q=proj&namespace=..".to_string(),
        "type=code&q=proj".to_string(),
    ] {
        let body = env
            .error(&format!("/_api/v1/search?{query}"), &bearer, StatusCode::BAD_REQUEST)
            .await;
        assert_eq!(body["code"], "invalid_parameter", "{query}");
    }
    // Regex syntax is text to find, never a pattern to run.
    let literal = env.get("/_api/v1/search?type=repos&q=(a%2B)%2B%24", &bearer).await;
    assert!(items(&literal).is_empty());
}

#[tokio::test]
async fn one_request_examines_at_most_the_budget_of_repos() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let mut uids = Vec::new();
    for i in 0..=MAX_SEARCH_REPOS {
        uids.push(env.repo(&format!("alice/needle-{i}"), "x").await.uid);
    }
    let named: Vec<&Uid> = uids.iter().collect();
    let bearer = env.reader(&named).await;

    let first = env.get("/_api/v1/search?type=repos&q=needle&limit=100", &bearer).await;
    assert_eq!(items(&first).len(), MAX_SEARCH_REPOS);
    assert_eq!(first["budget_exhausted"], true);
    let cursor = first["next_cursor"].as_str().unwrap();
    let second = env
        .get(
            &format!("/_api/v1/search?type=repos&q=needle&limit=100&cursor={cursor}"),
            &bearer,
        )
        .await;
    assert_eq!(items(&second).len(), 1);
    assert_eq!(second["budget_exhausted"], false);
    assert!(second["next_cursor"].is_null());
    let mut all = names(&first);
    all.extend(names(&second));
    assert_eq!(all.len(), MAX_SEARCH_REPOS + 1);
}

#[tokio::test]
async fn namespace_and_repo_narrow_the_search() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let a = env.repo("alice/needle-a", "x").await.uid;
    let b = env.repo("team/needle-b", "x").await.uid;
    let _ = gitquarry_core::domain::repo::set_permission(&env.ctx, &b, "alice", Some(Permission::Reporter), Locale::En)
        .await
        .unwrap();
    env.index(&a, &["needle in a"]).await;
    env.index(&b, &["needle in b"]).await;
    let bearer = env.reader(&[&a, &b]).await;

    let in_team = env
        .get("/_api/v1/search?type=repos&q=needle&namespace=team", &bearer)
        .await;
    assert_eq!(names(&in_team), set(&["team/needle-b"]));
    let only_a = env
        .get(&format!("/_api/v1/search?type=commits&q=needle&repo={a}"), &bearer)
        .await;
    let subjects: Vec<&str> = items(&only_a).iter().map(|c| c["subject"].as_str().unwrap()).collect();
    assert_eq!(subjects, ["needle in a"]);
}

#[tokio::test]
async fn a_repo_the_token_cannot_see_is_the_same_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let own = env.repo("alice/proj", "x").await.uid;
    let unnamed = env.repo("alice/other", "x").await.uid;
    let foreign = env.repo("bob/secret", "x").await.uid;
    let bearer = env.reader(&[&own, &foreign]).await;

    let mut answers = BTreeSet::new();
    for kind in ["repos", "merges", "commits", "code"] {
        for repo in [
            "zz".to_string(),
            "0".repeat(32),
            unnamed.to_string(),
            foreign.to_string(),
            own.as_str().to_uppercase(),
        ] {
            let body = env
                .error(
                    &format!("/_api/v1/search?type={kind}&q=x&repo={repo}"),
                    &bearer,
                    StatusCode::NOT_FOUND,
                )
                .await;
            answers.insert(body.to_string());
        }
    }
    assert_eq!(answers.len(), 1, "{answers:?}");
}

#[tokio::test]
async fn code_is_searched_in_the_one_repo_named() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let resolved = env.repo("alice/proj", "x").await;
    let work = Work::new().await;
    work.commit(&[("src/lib.rs", "fn needle() {}\n")], "first").await;
    work.push(&resolved, "refs/heads/main").await;
    let bearer = env.reader(&[&resolved.uid]).await;

    let body = env
        .get(
            &format!("/_api/v1/search?type=code&q=needle&repo={}", resolved.uid),
            &bearer,
        )
        .await;
    assert!(body["revision"].is_string());
    assert_eq!(items(&body).len(), 1);
    assert_eq!(items(&body)[0]["path"], "src/lib.rs");
    assert_eq!(items(&body)[0]["line"], 1);
}

#[tokio::test]
async fn a_token_without_repo_read_is_forbidden() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let uid = env.repo("alice/proj", "x").await.uid;
    let bearer = env.token(&[ApiScope::TrackerRead], &[&uid], BTreeMap::new()).await;
    let body = env
        .error("/_api/v1/search?type=repos&q=proj", &bearer, StatusCode::FORBIDDEN)
        .await;
    assert_eq!(body["code"], "forbidden");
}

/// Gives a stored record a status no version writes: it still decrypts, but
/// can't be parsed.
async fn damage(ctx: &AppContext, collection: &s3db::Collection, name: &str) {
    let backend = ctx.backend();
    let (record, etag) = collection
        .get::<Value>(backend.as_ref(), &ctx.cipher, name)
        .await
        .unwrap();
    let mut record = record.unwrap();
    record["status"] = "Archived".into();
    let _ = collection
        .put(backend.as_ref(), &ctx.cipher, name, &record, etag.as_deref())
        .await
        .unwrap();
}

/// Overwrites the object at `key` with bytes no key opens.
async fn garble(ctx: &AppContext, key: &str) {
    let backend = ctx.backend();
    let (_sealed, etag) = backend.get(key).await.unwrap();
    assert!(etag.is_some(), "nothing at {key}");
    let _ = backend
        .put_cas(key, b"not sealed".to_vec(), etag.as_deref())
        .await
        .unwrap();
}

/// One damaged merge request took the list and the search of its repo, and
/// of every other repo in the same search, down with it (#918).
#[test]
fn a_damaged_merge_request_is_counted_and_logged_beside_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let logged = gitquarry_test_support::warnings(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let env = Env::new(dir.path()).await;
            let (damaged, whole) = (env.repo("alice/a", "").await.uid, env.repo("alice/b", "").await.uid);
            for number in [1, 2, 3] {
                env.merge_request(&damaged, number, "needle", MrStatus::Open).await;
            }
            env.merge_request(&whole, 1, "needle", MrStatus::Open).await;
            damage(&env.ctx, &merge_requests::merges_collection(&damaged), "2").await;
            let bearer = env.reader(&[&damaged, &whole]).await;
            let numbers =
                |body: &Value| -> Vec<u64> { items(body).iter().map(|mr| mr["number"].as_u64().unwrap()).collect() };

            let list = env.get(&format!("/_api/v1/repos/{damaged}/merges"), &bearer).await;
            assert_eq!(numbers(&list), [3, 1]);
            assert_eq!(list["unreadable"], 1, "{list}");
            let closed = env
                .get(&format!("/_api/v1/repos/{damaged}/merges?status=closed"), &bearer)
                .await;
            assert!(items(&closed).is_empty());
            assert_eq!(closed["unreadable"], 1, "it may be a closed one: {closed}");
            let list = env.get(&format!("/_api/v1/repos/{whole}/merges"), &bearer).await;
            assert_eq!(list["unreadable"], 0, "{list}");

            let hits = env.get("/_api/v1/search?type=merges&q=needle", &bearer).await;
            assert_eq!(items(&hits).len(), 3, "{hits}");
            assert_eq!(hits["unreadable"], 1, "{hits}");
        });
    });
    assert!(
        logged.contains("gitquarry_core::storage::thread") && logged.contains("/merges/2.json"),
        "{logged}"
    );
}

/// Failing to decrypt means the wrong key or a swapped object, which leaving
/// the record out would hide.
#[tokio::test]
async fn a_merge_request_that_does_not_decrypt_still_fails_the_list() {
    let dir = tempfile::tempdir().unwrap();
    let env = Env::new(dir.path()).await;
    let repo = env.repo("alice/a", "").await.uid;
    for number in [1, 2] {
        env.merge_request(&repo, number, "needle", MrStatus::Open).await;
    }
    garble(&env.ctx, &format!("repos/{repo}/merges/2.json")).await;
    let bearer = env.reader(&[&repo]).await;
    for uri in [
        format!("/_api/v1/repos/{repo}/merges"),
        "/_api/v1/search?type=merges&q=needle".to_string(),
    ] {
        env.error(&uri, &bearer, StatusCode::INTERNAL_SERVER_ERROR).await;
    }
}
