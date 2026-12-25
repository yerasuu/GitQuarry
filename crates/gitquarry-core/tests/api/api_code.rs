//! `/_api/v1/repos/{uid}/{tree,blob,commits,diff,search}` as a client sees
//! them, through `api::router`, over a real history pushed into a repo: at a
//! resolved revision, inside the token's paths and under the caps.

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
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

struct Fixture {
    ctx: Arc<AppContext>,
    owner: Uid,
    repo: Uid,
    /// The commit tagged `v1`.
    first: String,
    /// `main`'s tip.
    second: String,
    _work: Work,
}

/// `alice/proj`, pushed with two commits on `main`, `v1` on the first.
async fn fixture(dir: &Path, section: ApiSection) -> Fixture {
    fixture_with(dir, section, &[]).await
}

/// [`fixture`] with `extra` files in the second commit.
async fn fixture_with(dir: &Path, section: ApiSection, extra: &[(&str, &str)]) -> Fixture {
    let ctx = Arc::new(AppContext {
        api_limits: ApiLimits::new(&section),
        ..gitquarry_test_support::ctx(dir)
    });
    let alice = account(&ctx, "alice", None).await;
    let resolved = gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    let first = work
        .commit(
            &[
                ("README.md", "hello\n"),
                ("src/api/v1.rs", "fn v1() {}\n// needle one\n"),
                ("src/apis.rs", "// needle outside\n"),
                ("secret/keys.txt", "Needle secret\n"),
                ("bin.dat", "a\0b needle"),
            ],
            "first",
        )
        .await;
    git(work.path(), &["tag", "v1"]).await;
    let big: String = (1..=2000).map(|n| format!("line {n:04} of the big file\n")).collect();
    let mut files = vec![
        ("src/api/v1.rs", "fn v1() {}\n// needle one\n// needle two\n"),
        ("big.txt", big.as_str()),
    ];
    files.extend_from_slice(extra);
    let second = work.commit(&files, "second").await;
    work.push(&resolved, "refs/heads/main").await;
    let repo = ctx.resolve_repo("alice/proj").await.unwrap().unwrap().uid;
    Fixture {
        ctx,
        owner: alice.uid,
        repo,
        first,
        second,
        _work: work,
    }
}

impl Fixture {
    /// A bearer for an API token over the repo with `scopes`, confined to
    /// `paths` when there are any.
    async fn token(&self, scopes: &[ApiScope], paths: &[&str]) -> String {
        let mut grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            paths: BTreeMap::new(),
        };
        if !paths.is_empty() {
            let paths = paths.iter().map(|p| p.to_string()).collect::<BTreeSet<_>>();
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

    /// `uri` with `/repos/:uid/` standing for the fixture's repo.
    async fn call(&self, method: Method, uri: &str, bearer: &str) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        let uri = uri.replace("/repos/:uid/", &format!("/repos/{}/", self.repo));
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, bearer)
            .body(Body::empty())
            .unwrap();
        send(&app, request).await
    }

    async fn get(&self, uri: &str, bearer: &str) -> Page {
        self.call(Method::GET, uri, bearer).await
    }

    /// The JSON body of a `200`.
    async fn ok(&self, uri: &str, bearer: &str) -> Value {
        let page = self.get(uri, bearer).await;
        assert_eq!(page.status, StatusCode::OK, "{uri}: {}", page.body);
        json(&page)
    }

    /// The status and error code of a failure.
    async fn fails(&self, uri: &str, bearer: &str) -> (StatusCode, String) {
        let page = self.get(uri, bearer).await;
        let code = json(&page)["code"].as_str().unwrap_or_default().to_string();
        (page.status, code)
    }
}

fn json(page: &Page) -> Value {
    assert_eq!(page.headers[header::CONTENT_TYPE], "application/json", "{}", page.body);
    serde_json::from_str(&page.body).unwrap()
}

const READ: &[ApiScope] = &[ApiScope::RepoRead];

#[tokio::test]
async fn tree_pages_through_a_directory_at_the_resolved_revision() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), ApiSection::default()).await;
    let bearer = fx.token(READ, &[]).await;

    let mut names = Vec::new();
    let mut uri = "/_api/v1/repos/:uid/tree?limit=2".to_string();
    loop {
        let body = fx.ok(&uri, &bearer).await;
        assert_eq!(body["revision"], fx.second.as_str());
        assert_eq!(body["path"], "");
        let items = body["items"].as_array().unwrap();
        assert!(items.len() <= 2);
        names.extend(items.iter().map(|i| i["name"].as_str().unwrap().to_string()));
        match body["next_cursor"].as_str() {
            Some(cursor) => uri = format!("/_api/v1/repos/:uid/tree?limit=2&cursor={cursor}"),
            None => break,
        }
    }
    assert_eq!(names, ["README.md", "big.txt", "bin.dat", "secret", "src"]);

    let body = fx.ok("/_api/v1/repos/:uid/tree?path=src&rev=v1", &bearer).await;
    assert_eq!(body["revision"], fx.first.as_str());
    let items = body["items"].as_array().unwrap();
    assert_eq!(items[0]["name"], "api");
    assert_eq!(items[0]["path"], "src/api");
    assert_eq!(items[0]["type"], "tree");
    assert_eq!(items[0]["mode"], "040000");
    assert_eq!(items[0]["size"], Value::Null);
    assert_eq!(items[1]["path"], "src/apis.rs");
    assert_eq!(items[1]["type"], "blob");
    assert_eq!(items[1]["mode"], "100644");
    assert_eq!(items[1]["size"], 18);
    assert_eq!(items[1]["sha"].as_str().unwrap().len(), 40);
}

#[tokio::test]
async fn a_bad_path_or_rev_is_a_structured_error() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), ApiSection::default()).await;
    let bearer = fx.token(READ, &[]).await;

    for (uri, status, code) in [
        (
            "/_api/v1/repos/:uid/tree?path=README.md",
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
        ),
        (
            "/_api/v1/repos/:uid/tree?path=src/*",
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        ("/_api/v1/repos/:uid/tree?path=nope", StatusCode::NOT_FOUND, "not_found"),
        (
            "/_api/v1/repos/:uid/tree?path=README.md/x",
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            "/_api/v1/repos/:uid/tree?path=../etc",
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
        ),
        (
            "/_api/v1/repos/:uid/tree?path=src/",
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
        ),
        (
            "/_api/v1/repos/:uid/tree?rev=-x",
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
        ),
        (
            "/_api/v1/repos/:uid/tree?rev=v1..main",
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
        ),
        ("/_api/v1/repos/:uid/tree?rev=nope", StatusCode::NOT_FOUND, "not_found"),
        (
            "/_api/v1/repos/0123456789abcdef0123456789abcdef/tree",
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        ("/_api/v1/repos/not-a-uid/tree", StatusCode::NOT_FOUND, "not_found"),
        ("/_api/v1/repos/:uid/blob", StatusCode::BAD_REQUEST, "invalid_parameter"),
        (
            "/_api/v1/repos/:uid/blob?path=src",
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
        ),
        (
            "/_api/v1/repos/:uid/blob?path=nope.rs",
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            "/_api/v1/repos/:uid/blob?path=README.md&start=0",
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
        ),
        (
            "/_api/v1/repos/:uid/blob?path=README.md&start=3&end=2",
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
        ),
        (
            "/_api/v1/repos/:uid/blob?path=README.md&start=5",
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
        ),
        (
            "/_api/v1/repos/:uid/commits?since=nope",
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        ("/_api/v1/repos/:uid/diff", StatusCode::BAD_REQUEST, "invalid_parameter"),
        (
            "/_api/v1/repos/:uid/diff?base=-p",
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
        ),
        ("/_api/v1/repos/:uid/diff?base=nope", StatusCode::NOT_FOUND, "not_found"),
        (
            "/_api/v1/repos/:uid/search",
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
        ),
        (
            "/_api/v1/repos/:uid/search?q=-e",
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
        ),
        (
            "/_api/v1/repos/:uid/search?q=x&ignore_case=maybe",
            StatusCode::BAD_REQUEST,
            "invalid_parameter",
        ),
    ] {
        assert_eq!(fx.fails(uri, &bearer).await, (status, code.to_string()), "{uri}");
    }

    let page = fx.call(Method::POST, "/_api/v1/repos/:uid/tree", &bearer).await;
    assert_eq!(page.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(json(&page)["code"], "method_not_allowed");
}

#[tokio::test]
async fn blob_answers_text_line_ranges_and_binary_facts() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), ApiSection::default()).await;
    let bearer = fx.token(READ, &[]).await;

    let body = fx.ok("/_api/v1/repos/:uid/blob?path=src/api/v1.rs", &bearer).await;
    assert_eq!(body["revision"], fx.second.as_str());
    assert_eq!(body["content"], "fn v1() {}\n// needle one\n// needle two\n");
    assert_eq!(body["lines"], 3);
    assert_eq!(body["start_line"], 1);
    assert_eq!(body["end_line"], 3);
    assert_eq!(body["binary"], false);
    assert_eq!(body["truncated"], false);
    assert_eq!(body["mode"], "100644");
    assert_eq!(body["size"], 39);

    let body = fx
        .ok("/_api/v1/repos/:uid/blob?path=big.txt&start=10&end=11", &bearer)
        .await;
    assert_eq!(
        body["content"],
        "line 0010 of the big file\nline 0011 of the big file\n"
    );
    assert_eq!(body["start_line"], 10);
    assert_eq!(body["end_line"], 11);
    assert_eq!(body["lines"], 2000);
    assert_eq!(body["truncated"], false);

    let at_v1 = fx
        .ok("/_api/v1/repos/:uid/blob?path=src/api/v1.rs&rev=v1", &bearer)
        .await;
    assert_eq!(at_v1["revision"], fx.first.as_str());
    assert_eq!(at_v1["content"], "fn v1() {}\n// needle one\n");

    let body = fx.ok("/_api/v1/repos/:uid/blob?path=bin.dat", &bearer).await;
    assert_eq!(body["binary"], true);
    assert_eq!(body["content"], Value::Null);
    assert_eq!(body["size"], 10);
}

#[tokio::test]
async fn a_blob_or_diff_over_the_byte_cap_comes_back_cut_and_flagged() {
    let dir = tempfile::tempdir().unwrap();
    let section = ApiSection {
        max_response_bytes: 8192,
        ..ApiSection::default()
    };
    let fx = fixture(dir.path(), section).await;
    let bearer = fx.token(READ, &[]).await;

    let body = fx.ok("/_api/v1/repos/:uid/blob?path=big.txt", &bearer).await;
    assert_eq!(body["truncated"], true);
    let content = body["content"].as_str().unwrap();
    assert!(content.len() <= 4096, "{}", content.len());
    assert!(content.ends_with('\n'));
    let end = body["end_line"].as_u64().unwrap();
    assert_eq!(content.lines().count() as u64, end);
    assert!(end < 2000);

    let next = fx
        .ok(
            &format!("/_api/v1/repos/:uid/blob?path=big.txt&start={}", end + 1),
            &bearer,
        )
        .await;
    assert_eq!(next["start_line"], end + 1);
    assert!(
        next["content"]
            .as_str()
            .unwrap()
            .starts_with(&format!("line {:04}", end + 1))
    );

    let body = fx.ok("/_api/v1/repos/:uid/diff?base=v1", &bearer).await;
    assert_eq!(body["truncated"], true);
    let patch = body["patch"].as_str().unwrap();
    assert!(patch.len() <= 4096 && patch.ends_with('\n'), "{}", patch.len());
}

#[tokio::test]
async fn log_pages_commits_filtered_by_range_and_path() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), ApiSection::default()).await;
    let bearer = fx.token(READ, &[]).await;

    let body = fx.ok("/_api/v1/repos/:uid/commits?limit=1", &bearer).await;
    assert_eq!(body["revision"], fx.second.as_str());
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["sha"], fx.second.as_str());
    assert_eq!(items[0]["subject"], "second");
    assert_eq!(items[0]["author"]["name"], "Test Author");
    assert_eq!(items[0]["author"]["email"], "test@example.com");
    assert!(items[0]["date"].as_str().unwrap().contains('T'), "{}", items[0]["date"]);
    let cursor = body["next_cursor"].as_str().unwrap();

    let body = fx
        .ok(&format!("/_api/v1/repos/:uid/commits?limit=1&cursor={cursor}"), &bearer)
        .await;
    assert_eq!(body["items"][0]["sha"], fx.first.as_str());
    assert_eq!(body["next_cursor"], Value::Null);

    // A cursor resumes only the listing it came from.
    let (status, code) = fx
        .fails(
            &format!("/_api/v1/repos/:uid/commits?limit=1&path=src&cursor={cursor}"),
            &bearer,
        )
        .await;
    assert_eq!((status, code.as_str()), (StatusCode::BAD_REQUEST, "invalid_cursor"));

    let body = fx.ok("/_api/v1/repos/:uid/commits?since=v1", &bearer).await;
    assert_eq!(body["since"], fx.first.as_str());
    let shas: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["sha"].as_str().unwrap())
        .collect();
    assert_eq!(shas, [fx.second.as_str()]);

    let body = fx.ok("/_api/v1/repos/:uid/commits?path=README.md", &bearer).await;
    let shas: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["sha"].as_str().unwrap())
        .collect();
    assert_eq!(shas, [fx.first.as_str()]);
}

#[tokio::test]
async fn diff_lists_files_and_patch_between_two_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), ApiSection::default()).await;
    let bearer = fx.token(READ, &[]).await;

    let body = fx.ok("/_api/v1/repos/:uid/diff?base=v1", &bearer).await;
    assert_eq!(body["revision"], fx.second.as_str());
    assert_eq!(body["base"], fx.first.as_str());
    assert_eq!(body["truncated"], false);
    let files = body["files"].as_array().unwrap();
    let paths: Vec<&str> = files.iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(paths, ["big.txt", "src/api/v1.rs"]);
    assert_eq!(files[1]["additions"], 1);
    assert_eq!(files[1]["deletions"], 0);
    assert_eq!(files[1]["binary"], false);
    assert!(body["patch"].as_str().unwrap().contains("+// needle two\n"));

    let body = fx.ok("/_api/v1/repos/:uid/diff?base=v1&path=src", &bearer).await;
    let files = body["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert!(!body["patch"].as_str().unwrap().contains("big.txt"));
}

#[tokio::test]
async fn search_finds_fixed_strings_in_text_files_page_by_page() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), ApiSection::default()).await;
    let bearer = fx.token(READ, &[]).await;

    let body = fx.ok("/_api/v1/repos/:uid/search?q=needle", &bearer).await;
    assert_eq!(body["revision"], fx.second.as_str());
    assert_eq!(body["truncated"], false);
    let hits: Vec<(String, u64)> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["path"].as_str().unwrap().to_string(), m["line"].as_u64().unwrap()))
        .collect();
    // bin.dat is binary and the case differs in secret/keys.txt.
    assert_eq!(
        hits,
        [
            ("src/api/v1.rs".to_string(), 2),
            ("src/api/v1.rs".to_string(), 3),
            ("src/apis.rs".to_string(), 1),
        ]
    );
    assert_eq!(body["items"][0]["text"], "// needle one");

    let body = fx
        .ok("/_api/v1/repos/:uid/search?q=needle&ignore_case=true", &bearer)
        .await;
    assert_eq!(body["items"].as_array().unwrap().len(), 4);

    let body = fx.ok("/_api/v1/repos/:uid/search?q=needle&limit=2", &bearer).await;
    assert_eq!(body["items"].as_array().unwrap().len(), 2);
    let cursor = body["next_cursor"].as_str().unwrap();
    let body = fx
        .ok(
            &format!("/_api/v1/repos/:uid/search?q=needle&limit=2&cursor={cursor}"),
            &bearer,
        )
        .await;
    assert_eq!(body["items"][0]["path"], "src/apis.rs");
    assert_eq!(body["next_cursor"], Value::Null);

    let body = fx.ok("/_api/v1/repos/:uid/search?q=needle&path=src/api", &bearer).await;
    assert_eq!(body["items"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_path_confined_token_reads_nothing_outside_its_paths() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), ApiSection::default()).await;
    let bearer = fx.token(READ, &["src/api"]).await;

    for uri in [
        "/_api/v1/repos/:uid/tree",
        "/_api/v1/repos/:uid/tree?path=src",
        "/_api/v1/repos/:uid/blob?path=secret/keys.txt",
        "/_api/v1/repos/:uid/blob?path=src/apis.rs",
        "/_api/v1/repos/:uid/commits",
        "/_api/v1/repos/:uid/commits?path=src",
        "/_api/v1/repos/:uid/diff?base=v1",
        "/_api/v1/repos/:uid/diff?base=v1&path=src/apis.rs",
        "/_api/v1/repos/:uid/search?q=needle",
        "/_api/v1/repos/:uid/search?q=needle&path=src",
    ] {
        assert_eq!(
            fx.fails(uri, &bearer).await,
            (StatusCode::FORBIDDEN, "forbidden".to_string()),
            "{uri}"
        );
    }

    let body = fx.ok("/_api/v1/repos/:uid/tree?path=src/api", &bearer).await;
    assert_eq!(body["items"][0]["path"], "src/api/v1.rs");
    fx.ok("/_api/v1/repos/:uid/blob?path=src/api/v1.rs", &bearer).await;
    let body = fx.ok("/_api/v1/repos/:uid/commits?path=src/api", &bearer).await;
    assert_eq!(body["items"].as_array().unwrap().len(), 2);
    let body = fx.ok("/_api/v1/repos/:uid/diff?base=v1&path=src/api", &bearer).await;
    assert_eq!(body["files"].as_array().unwrap().len(), 1);
    let body = fx
        .ok(
            "/_api/v1/repos/:uid/search?q=needle&ignore_case=true&path=src/api",
            &bearer,
        )
        .await;
    for hit in body["items"].as_array().unwrap() {
        assert!(hit["path"].as_str().unwrap().starts_with("src/api/"), "{hit}");
    }
}

#[tokio::test]
async fn a_token_without_repo_read_finds_no_repo() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), ApiSection::default()).await;
    let bearer = fx.token(&[ApiScope::TrackerRead], &[]).await;

    assert_eq!(
        fx.fails("/_api/v1/repos/:uid/tree", &bearer).await,
        (StatusCode::NOT_FOUND, "not_found".to_string())
    );
}

#[tokio::test]
async fn past_the_size_threshold_log_and_search_need_a_path() {
    let dir = tempfile::tempdir().unwrap();
    let section = ApiSection {
        path_required_above_mib: 0,
        ..ApiSection::default()
    };
    let fx = fixture(dir.path(), section).await;
    let bearer = fx.token(READ, &[]).await;

    for uri in ["/_api/v1/repos/:uid/commits", "/_api/v1/repos/:uid/search?q=needle"] {
        assert_eq!(
            fx.fails(uri, &bearer).await,
            (StatusCode::BAD_REQUEST, "invalid_parameter".to_string()),
            "{uri}"
        );
    }
    fx.ok("/_api/v1/repos/:uid/commits?path=src", &bearer).await;
    fx.ok("/_api/v1/repos/:uid/search?q=needle&path=src", &bearer).await;
    fx.ok("/_api/v1/repos/:uid/tree", &bearer).await;
}

#[tokio::test]
async fn a_search_past_its_scan_cap_says_it_was_truncated() {
    let dir = tempfile::tempdir().unwrap();
    let many: String = (1..=80_000).map(|n| format!("needle {n}\n")).collect();
    let fx = fixture_with(dir.path(), ApiSection::default(), &[("many.txt", &many)]).await;
    let bearer = fx.token(READ, &[]).await;

    let body = fx
        .ok("/_api/v1/repos/:uid/search?q=needle&path=many.txt", &bearer)
        .await;
    assert_eq!(body["truncated"], true);
    assert_eq!(body["items"][0]["text"], "needle 1");
    assert!(body["next_cursor"].is_string());
}

#[tokio::test]
async fn an_unknown_or_malformed_uid_answers_as_a_repo_the_token_cannot_read() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), ApiSection::default()).await;
    let bearer = fx.token(READ, &[]).await;
    let other = gitquarry_core::domain::repo::create(&fx.ctx, "alice/other", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
        .uid;
    let reference = fx.get("/_api/v1/repos/not-a-uid/tree", &bearer).await;
    assert_eq!(reference.status, StatusCode::NOT_FOUND);
    for op in [
        "tree",
        "blob?path=README.md",
        "commits",
        "diff?base=v1",
        "search?q=needle",
    ] {
        for repo in [
            "not-a-uid".to_string(),
            Uid::new().to_string(),
            other.to_string(),
            fx.repo.to_string().to_uppercase(),
        ] {
            let page = fx.get(&format!("/_api/v1/repos/{repo}/{op}"), &bearer).await;
            assert_eq!(page.status, StatusCode::NOT_FOUND, "{repo}/{op}: {}", page.body);
            assert_eq!(page.body, reference.body, "{repo}/{op}");
        }
    }
}

#[tokio::test]
async fn the_name_addressed_code_routes_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path(), ApiSection::default()).await;
    let bearer = fx.token(READ, &[]).await;
    for op in ["tree", "blob", "log", "diff", "search"] {
        let uri = format!("/_api/v1/code/{op}/alice/proj?path=README.md&base=v1&q=x");
        let (status, code) = fx.fails(&uri, &bearer).await;
        assert_eq!((status, code.as_str()), (StatusCode::NOT_FOUND, "not_found"), "{uri}");
    }
    let (status, _) = fx.fails("/_api/v1/repos/:uid/log", &bearer).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
