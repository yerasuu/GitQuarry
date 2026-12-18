//! `/_api/v1/releases/…` as a client sees them, through `api::router`, over
//! a real history pushed into a repo: listing, viewing, creating (on an
//! existing tag or a new one), editing, deleting, and uploading,
//! downloading and deleting assets, with the token's scopes, its ceiling
//! and its owner's permission applied.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use gitquarry_core::api;
use gitquarry_core::api::idempotency;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::domain;
use gitquarry_core::auth::domain::pat::Lifetime;
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::storage::audit;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::list_all_keys;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Work, account, send};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const READ: &[ApiScope] = &[ApiScope::RepoRead];
const WRITE: &[ApiScope] = &[ApiScope::RepoWrite];

struct Fixture {
    ctx: Arc<AppContext>,
    repo: Uid,
    resolved: ResolvedRepo,
    /// `main`'s tip; `v1.0` tags its first commit.
    main: String,
    first: String,
    _work: Work,
}

/// `alice/proj` with two commits on `main` and the tag `v1.0` on the first.
/// `bob` is a developer on it, `carol` a reporter.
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
        gitquarry_core::domain::repo::set_permission(&ctx, &resolved.uid, user, Some(permission), Locale::En)
            .await
            .unwrap();
    }
    let work = Work::new().await;
    let first = work.commit(&[("readme.md", "one\n")], "first").await;
    gitquarry_test_support::git(work.path(), &["tag", "v1.0"]).await;
    let main = work.commit(&[("readme.md", "two\n")], "second").await;
    work.push(&resolved, "refs/heads/main").await;
    Fixture {
        repo: resolved.uid.clone(),
        ctx,
        resolved,
        main,
        first,
        _work: work,
    }
}

impl Fixture {
    async fn token_on(&self, username: &str, scopes: &[ApiScope], repo: &Uid, grant_paths: &[&str]) -> String {
        let (user, _) = gitquarry_core::auth::access::get_user(self.ctx.backend().as_ref(), &self.ctx.cipher, username)
            .await
            .unwrap();
        let mut grant = ApiGrant {
            scopes: scopes.iter().copied().collect(),
            paths: BTreeMap::new(),
        };
        if !grant_paths.is_empty() {
            let paths = grant_paths.iter().map(|p| p.to_string()).collect::<BTreeSet<_>>();
            grant.paths.insert(repo.clone(), paths);
        }
        let repos = BTreeMap::from([(repo.clone(), Permission::Owner)]);
        let secret = domain::pat::create_api(&self.ctx, &user.unwrap().uid, "agent", repos, grant, Lifetime::Default)
            .await
            .unwrap()
            .unwrap()
            .1;
        format!("Bearer {secret}")
    }

    async fn token(&self, username: &str, scopes: &[ApiScope]) -> String {
        self.token_on(username, scopes, &self.repo, &[]).await
    }

    async fn request(&self, request: Request<Body>) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        send(&app, request).await
    }

    async fn call(&self, method: Method, uri: &str, bearer: &str, body: Option<Value>, key: Option<&str>) -> Page {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, bearer);
        if let Some(key) = key {
            request = request.header(idempotency::HEADER, key);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        self.request(request.body(body).unwrap()).await
    }

    async fn get(&self, uri: &str, bearer: &str) -> Page {
        self.call(Method::GET, uri, bearer, None, None).await
    }

    async fn post(&self, uri: &str, bearer: &str, body: Value) -> Page {
        self.call(Method::POST, uri, bearer, Some(body), None).await
    }

    async fn upload(&self, uri: &str, bearer: &str, bytes: Vec<u8>) -> Page {
        self.upload_keyed(uri, bearer, bytes, None).await
    }

    async fn upload_keyed(&self, uri: &str, bearer: &str, bytes: Vec<u8>, key: Option<&str>) -> Page {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::AUTHORIZATION, bearer)
            .header(header::CONTENT_LENGTH, bytes.len());
        if let Some(key) = key {
            request = request.header(idempotency::HEADER, key);
        }
        self.request(request.body(Body::from(bytes)).unwrap()).await
    }

    /// Creates the release of `v1.0` as `bearer`'s owner and waits for the
    /// two source archives the create generates in the background.
    async fn release_v1(&self, bearer: &str) {
        let page = self
            .post(
                "/_api/v1/releases/create/alice/proj",
                bearer,
                json!({"tag": "v1.0", "title": "First", "notes": "hello"}),
            )
            .await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        for _ in 0..600 {
            let view = body(&self.get("/_api/v1/releases/view/alice/proj?tag=v1.0", bearer).await);
            if view["assets"].as_array().unwrap().len() == 2 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the source archives never showed up");
    }

    async fn tag(&self, name: &str) -> Option<String> {
        let (manifest, _) = self.resolved.remote.get_manifest().await.unwrap();
        manifest.refs.get(&format!("refs/tags/{name}")).cloned()
    }

    /// Bucket keys under some release's `assets/`.
    async fn asset_objects(&self) -> Vec<String> {
        list_all_keys(self.ctx.backend().as_ref(), "")
            .await
            .unwrap()
            .into_iter()
            .filter(|key| key.contains("/releases/") && key.contains("/assets/"))
            .collect()
    }
}

fn body(page: &Page) -> Value {
    assert_eq!(page.headers[header::CONTENT_TYPE], "application/json", "{}", page.body);
    serde_json::from_str(&page.body).unwrap()
}

fn code(page: &Page) -> String {
    body(page)["code"].as_str().unwrap().to_string()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn create_list_view_edit_and_delete_a_release() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let alice_read = fx.token("alice", READ).await;

    let page = fx
        .post(
            "/_api/v1/releases/create/alice/proj",
            &bob,
            json!({"tag": "v1.0", "notes": "first cut", "prerelease": true}),
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(
        page.headers[header::LOCATION],
        "/_api/v1/releases/view/alice/proj?tag=v1.0"
    );
    let created = body(&page);
    assert_eq!(created["tag"], "v1.0");
    // No title given: the tag.
    assert_eq!(created["title"], "v1.0");
    assert_eq!(created["prerelease"], true);
    assert_eq!(created["draft"], false);
    assert_eq!(created["created_by"], "bob");
    assert_eq!(created["tag_created"], false);

    // A new tag at a branch, with notes generated since `v1.0`.
    let page = fx
        .post(
            "/_api/v1/releases/create/alice/proj",
            &bob,
            json!({"tag": "v2.0", "target": "main", "generate_notes": true, "draft": true}),
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let created = body(&page);
    assert_eq!(created["tag_created"], true);
    assert!(created["notes"].as_str().unwrap().contains("second"), "{created}");
    assert!(!created["notes"].as_str().unwrap().contains("first"), "{created}");
    assert_eq!(fx.tag("v2.0").await.as_deref(), Some(fx.main.as_str()));

    // A tag that exists at another commit than `target`, and one that
    // doesn't exist without a `target`.
    for request in [
        json!({"tag": "v1.0", "target": "main"}),
        json!({"tag": "v3.0"}),
        json!({"tag": "v3.0", "target": "no-such-branch"}),
        json!({"tag": "v3^0", "target": "main"}),
    ] {
        let page = fx.post("/_api/v1/releases/create/alice/proj", &bob, request).await;
        assert!(
            matches!(code(&page).as_str(), "invalid_parameter" | "already_exists"),
            "{}",
            page.body
        );
    }
    let page = fx
        .post("/_api/v1/releases/create/alice/proj", &bob, json!({"tag": "v1.0"}))
        .await;
    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
    assert_eq!(code(&page), "already_exists");

    // The draft exists only for a request that could publish it: alice owns
    // the repo, but her token only reads.
    let mut seen = Vec::new();
    let mut uri = "/_api/v1/releases/list/alice/proj?limit=1".to_string();
    loop {
        let page = body(&fx.get(&uri, &bob).await);
        seen.extend(
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["tag"].as_str().unwrap().to_string()),
        );
        match page["next_cursor"].as_str() {
            Some(cursor) => uri = format!("/_api/v1/releases/list/alice/proj?limit=1&cursor={cursor}"),
            None => break,
        }
    }
    seen.sort();
    assert_eq!(seen, ["v1.0", "v2.0"]);
    let listed = body(&fx.get("/_api/v1/releases/list/alice/proj", &alice_read).await);
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);
    assert_eq!(listed["items"][0]["tag"], "v1.0");
    let page = fx.get("/_api/v1/releases/view/alice/proj?tag=v2.0", &alice_read).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
    let view = body(&fx.get("/_api/v1/releases/view/alice/proj?tag=v1.0", &alice_read).await);
    assert_eq!(view["notes"], "first cut");
    assert_eq!(view["can_write"], false);

    let page = fx
        .call(
            Method::PATCH,
            "/_api/v1/releases/edit/alice/proj?tag=v2.0",
            &bob,
            Some(json!({"title": "Second", "draft": false})),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["title"], "Second");
    let view = body(&fx.get("/_api/v1/releases/view/alice/proj?tag=v2.0", &alice_read).await);
    assert_eq!(view["draft"], false);
    assert!(view["notes"].as_str().unwrap().contains("second"));

    let page = fx
        .call(
            Method::DELETE,
            "/_api/v1/releases/delete/alice/proj?tag=v2.0",
            &bob,
            None,
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = fx.get("/_api/v1/releases/view/alice/proj?tag=v2.0", &bob).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
    // The tag outlives its release.
    assert_eq!(fx.tag("v2.0").await.as_deref(), Some(fx.main.as_str()));

    let actions: Vec<(String, String)> = audit::list_recent(&fx.ctx.backend, &fx.ctx.cipher)
        .await
        .unwrap()
        .into_iter()
        .map(|e| (e.action, e.target))
        .collect();
    for (action, target) in [
        ("release.create", "alice/proj@v1.0"),
        ("tag.create", "alice/proj@v2.0"),
        ("release.create", "alice/proj@v2.0"),
        ("release.edit", "alice/proj@v2.0"),
        ("release.delete", "alice/proj@v2.0"),
    ] {
        assert!(
            actions.iter().any(|(a, t)| a == action && t == target),
            "{action} {target} missing from {actions:?}"
        );
    }
}

#[tokio::test]
async fn a_reporter_level_token_cannot_write_releases() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;

    // carol is a reporter on the repo, whatever her token allows; alice
    // owns it, but her token only reads.
    for bearer in [fx.token("carol", WRITE).await, fx.token("alice", READ).await] {
        for page in [
            fx.post("/_api/v1/releases/create/alice/proj", &bearer, json!({"tag": "v1.0"}))
                .await,
            fx.call(
                Method::PATCH,
                "/_api/v1/releases/edit/alice/proj?tag=v1.0",
                &bearer,
                Some(json!({"title": "Mine"})),
                None,
            )
            .await,
            fx.call(
                Method::DELETE,
                "/_api/v1/releases/delete/alice/proj?tag=v1.0",
                &bearer,
                None,
                None,
            )
            .await,
            fx.upload(
                "/_api/v1/releases/assets/upload/alice/proj?tag=v1.0&name=x.bin",
                &bearer,
                b"x".to_vec(),
            )
            .await,
        ] {
            assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
            assert_eq!(code(&page), "forbidden");
        }
        // Reading is what these tokens are for.
        let page = fx.get("/_api/v1/releases/view/alice/proj?tag=v1.0", &bearer).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    }
    let view = body(&fx.get("/_api/v1/releases/view/alice/proj?tag=v1.0", &bob).await);
    assert_eq!(view["title"], "First");
    assert_eq!(view["assets"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_token_that_does_not_name_the_repo_gets_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let other = gitquarry_core::domain::repo::create(&fx.ctx, "alice/other", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
        .uid;
    let elsewhere = fx.token_on("alice", WRITE, &other, &[]).await;

    for page in [
        fx.get("/_api/v1/releases/list/alice/proj", &elsewhere).await,
        fx.get("/_api/v1/releases/view/alice/proj?tag=v1.0", &elsewhere).await,
        fx.post(
            "/_api/v1/releases/create/alice/proj",
            &elsewhere,
            json!({"tag": "v1.0"}),
        )
        .await,
        fx.upload(
            "/_api/v1/releases/assets/upload/alice/proj?tag=v1.0&name=x.bin",
            &elsewhere,
            b"x".to_vec(),
        )
        .await,
        fx.get(
            "/_api/v1/releases/assets/download/alice/proj?tag=v1.0&name=x.bin",
            &elsewhere,
        )
        .await,
    ] {
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
        assert_eq!(code(&page), "not_found");
    }
}

#[tokio::test]
async fn a_path_confined_token_reaches_no_release() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let confined = fx.token_on("alice", WRITE, &fx.repo, &["docs"]).await;
    let page = fx.get("/_api/v1/releases/list/alice/proj", &confined).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    let page = fx
        .post("/_api/v1/releases/create/alice/proj", &confined, json!({"tag": "v1.0"}))
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(fx.resolved.remote.get_release("v1.0").await.unwrap().1, None);
}

#[tokio::test]
async fn the_same_idempotency_key_creates_one_release() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let request = json!({"tag": "v1.0", "title": "Once"});

    let mut replayed = Vec::new();
    for _ in 0..2 {
        let page = fx
            .call(
                Method::POST,
                "/_api/v1/releases/create/alice/proj",
                &bob,
                Some(request.clone()),
                Some("release-v1"),
            )
            .await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        assert_eq!(body(&page)["title"], "Once");
        replayed.push(page.headers.contains_key(idempotency::REPLAYED_HEADER));
    }
    assert_eq!(replayed, [false, true]);
    let page = body(&fx.get("/_api/v1/releases/list/alice/proj", &bob).await);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);

    let uri = "/_api/v1/releases/assets/upload/alice/proj?tag=v1.0&name=tool.bin";
    let mut replayed = Vec::new();
    for _ in 0..2 {
        let page = fx.upload_keyed(uri, &bob, b"tool".to_vec(), Some("tool-upload")).await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        replayed.push(page.headers.contains_key(idempotency::REPLAYED_HEADER));
    }
    assert_eq!(replayed, [false, true]);
    // The key is for that body only.
    let page = fx.upload_keyed(uri, &bob, b"other".to_vec(), Some("tool-upload")).await;
    assert_eq!(code(&page), "idempotency_key_reused", "{}", page.body);
    let view = body(&fx.get("/_api/v1/releases/view/alice/proj?tag=v1.0", &bob).await);
    let tools = view["assets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["name"] == "tool.bin")
        .count();
    assert_eq!(tools, 1);
}

#[tokio::test]
async fn a_dry_run_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;

    let page = fx
        .post(
            "/_api/v1/releases/create/alice/proj?dry_run=true",
            &bob,
            json!({"tag": "v2.0", "target": fx.first, "title": "Try"}),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["title"], "Try");
    assert_eq!(body(&page)["tag_created"], true);
    assert_eq!(fx.tag("v2.0").await, None);
    let page = body(&fx.get("/_api/v1/releases/list/alice/proj", &bob).await);
    assert_eq!(page["items"], json!([]));

    fx.release_v1(&bob).await;
    let page = fx
        .call(
            Method::PATCH,
            "/_api/v1/releases/edit/alice/proj?tag=v1.0&dry_run=true",
            &bob,
            Some(json!({"title": "Renamed", "draft": true})),
            None,
        )
        .await;
    assert_eq!(body(&page)["title"], "Renamed", "{}", page.body);
    let page = fx
        .upload(
            "/_api/v1/releases/assets/upload/alice/proj?tag=v1.0&name=tool.bin&dry_run=true",
            &bob,
            b"bytes".to_vec(),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["size"], 5);
    let archive = body(&fx.get("/_api/v1/releases/view/alice/proj?tag=v1.0", &bob).await)["assets"][0]["name"]
        .as_str()
        .unwrap()
        .to_string();
    let page = fx
        .call(
            Method::DELETE,
            &format!("/_api/v1/releases/assets/delete/alice/proj?tag=v1.0&name={archive}&dry_run=true"),
            &bob,
            None,
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = fx
        .call(
            Method::DELETE,
            "/_api/v1/releases/delete/alice/proj?tag=v1.0&dry_run=true",
            &bob,
            None,
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    let view = body(&fx.get("/_api/v1/releases/view/alice/proj?tag=v1.0", &bob).await);
    assert_eq!(view["title"], "First");
    assert_eq!(view["draft"], false);
    let names: Vec<&str> = view["assets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&archive.as_str()));
    assert!(!names.contains(&"tool.bin"));
}

#[tokio::test]
async fn an_uploaded_asset_downloads_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let alice_read = fx.token("alice", READ).await;
    fx.release_v1(&bob).await;

    // Past both axum's default 2 MiB body limit and the 1 MiB response cap
    // of the JSON answers.
    let bytes: Vec<u8> = (0..300_000u32)
        .flat_map(|i| format!("line {i:06} \u{fc}\n").into_bytes())
        .collect();
    assert!(bytes.len() > 3 * 1024 * 1024);
    let sha256 = hex(&Sha256::digest(&bytes));

    let page = fx
        .upload(
            "/_api/v1/releases/assets/upload/alice/proj?tag=v1.0&name=notes.txt",
            &bob,
            bytes.clone(),
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let asset = body(&page);
    assert_eq!(asset["name"], "notes.txt");
    assert_eq!(asset["size"], bytes.len());
    assert_eq!(asset["sha256"], sha256.as_str());
    assert_eq!(asset["content_type"], "text/plain; charset=utf-8");
    let url = "/_api/v1/releases/assets/download/alice/proj?tag=v1.0&name=notes.txt";
    assert_eq!(page.headers[header::LOCATION], url);
    assert_eq!(asset["download_url"], url);

    let page = fx.get(url, &alice_read).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.headers[header::CONTENT_TYPE], "text/plain; charset=utf-8");
    assert_eq!(page.headers[header::CONTENT_LENGTH], bytes.len().to_string().as_str());
    assert_eq!(
        page.headers[header::CONTENT_DISPOSITION],
        "attachment; filename=\"notes.txt\""
    );
    assert_eq!(hex(&Sha256::digest(page.body.as_bytes())), sha256);
    assert!(page.body.as_bytes() == bytes.as_slice());

    // Same name again is refused; nothing replaces it.
    let page = fx
        .upload(
            "/_api/v1/releases/assets/upload/alice/proj?tag=v1.0&name=notes.txt",
            &bob,
            b"other".to_vec(),
        )
        .await;
    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
    assert_eq!(code(&page), "already_exists");

    let page = fx
        .call(
            Method::DELETE,
            "/_api/v1/releases/assets/delete/alice/proj?tag=v1.0&name=notes.txt",
            &bob,
            None,
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = fx.get(url, &bob).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);

    let entries = audit::list_recent(&fx.ctx.backend, &fx.ctx.cipher).await.unwrap();
    for action in ["release.asset.add", "release.asset.remove"] {
        assert!(
            entries.iter().any(|e| e.action == action
                && e.target == "alice/proj@v1.0"
                && e.detail.as_deref() == Some("notes.txt")),
            "{action} missing"
        );
    }
}

#[tokio::test]
async fn an_upload_over_the_cap_is_refused_and_stores_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let before = fx.asset_objects().await;
    assert_eq!(before.len(), 2, "{before:?}");

    let request = Request::builder()
        .method(Method::POST)
        .uri("/_api/v1/releases/assets/upload/alice/proj?tag=v1.0&name=huge.bin")
        .header(header::AUTHORIZATION, &bob)
        .header(
            header::CONTENT_LENGTH,
            gitquarry_core::domain::release::MAX_ASSET_BYTES + 1,
        )
        .body(Body::from("not that much after all"))
        .unwrap();
    let page = fx.request(request).await;
    assert_eq!(page.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", page.body);
    assert_eq!(code(&page), "request_too_large");
    assert!(body(&page)["hint"].is_string());

    let view = body(&fx.get("/_api/v1/releases/view/alice/proj?tag=v1.0", &bob).await);
    assert_eq!(view["assets"].as_array().unwrap().len(), 2);
    assert_eq!(fx.asset_objects().await, before);
}

#[tokio::test]
async fn a_dry_run_upload_checks_the_declared_size() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let dry = "/_api/v1/releases/assets/upload/alice/proj?tag=v1.0&name=tool.bin&dry_run=true";

    let page = fx.upload(&format!("{dry}&size=1234"), &bob, Vec::new()).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["size"], 1234);

    let over = gitquarry_core::domain::release::MAX_ASSET_BYTES + 1;
    let page = fx.upload(&format!("{dry}&size={over}"), &bob, Vec::new()).await;
    assert_eq!(page.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", page.body);
    assert_eq!(code(&page), "request_too_large");

    let page = fx.upload(&format!("{dry}&size=lots"), &bob, Vec::new()).await;
    assert_eq!(page.status, StatusCode::BAD_REQUEST, "{}", page.body);
    assert_eq!(code(&page), "invalid_parameter");
}

#[tokio::test]
async fn deleting_a_release_deletes_its_assets() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let page = fx
        .upload(
            "/_api/v1/releases/assets/upload/alice/proj?tag=v1.0&name=tool.bin",
            &bob,
            vec![7; 4096],
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(fx.asset_objects().await.len(), 3);

    let page = fx
        .call(
            Method::DELETE,
            "/_api/v1/releases/delete/alice/proj?tag=v1.0",
            &bob,
            None,
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["assets"].as_array().unwrap().len(), 3);
    assert_eq!(fx.asset_objects().await, Vec::<String>::new());
    let page = fx
        .get(
            "/_api/v1/releases/assets/download/alice/proj?tag=v1.0&name=tool.bin",
            &bob,
        )
        .await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
    assert_eq!(fx.tag("v1.0").await.as_deref(), Some(fx.first.as_str()));
}
