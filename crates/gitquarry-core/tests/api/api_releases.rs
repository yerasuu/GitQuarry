//! `/_api/v1/repos/{uid}/releases…` as a client sees them, through `api::router`, over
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
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::remote::{AssetMeta, ReleaseMeta};
use gitquarry_core::storage::settings;
use gitquarry_core::storage::uid::Uid;
use gitquarry_core::storage::{Backend, Cas, get_json, list_all_keys, put_json};
use gitquarry_i18n::Locale;
use gitquarry_test_support::leaving_client::HeldWrite;
use gitquarry_test_support::undeletable::Undeletable;
use gitquarry_test_support::{Page, Work, account, send};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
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
    fixture_over(dir, |backend| backend).await
}

/// [`fixture`] over the backend `wrap` makes of the real one.
async fn fixture_over(dir: &Path, wrap: impl FnOnce(Arc<dyn Backend>) -> Arc<dyn Backend>) -> Fixture {
    let base = gitquarry_test_support::ctx(dir);
    let ctx = Arc::new(AppContext {
        backend: wrap(Arc::clone(&base.backend)),
        ..base
    });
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
            ..ApiGrant::default()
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

    /// `uri` with `/repos/:uid/` standing for the fixture's repo.
    fn uri(&self, uri: &str) -> String {
        uri.replace("/repos/:uid/", &format!("/repos/{}/", self.repo))
    }

    async fn request(&self, request: Request<Body>) -> Page {
        let app = axum::Router::new()
            .merge(api::router(&self.ctx))
            .with_state(Arc::clone(&self.ctx));
        send(&app, request).await
    }

    async fn call(&self, method: Method, uri: &str, bearer: &str, body: Option<Value>, key: Option<&str>) -> Page {
        self.call_if(method, uri, bearer, body, key, None).await
    }

    async fn call_if(
        &self,
        method: Method,
        uri: &str,
        bearer: &str,
        body: Option<Value>,
        key: Option<&str>,
        if_match: Option<&str>,
    ) -> Page {
        let mut request = Request::builder()
            .method(method)
            .uri(self.uri(uri))
            .header(header::HOST, "gq.example:8080")
            .header(header::AUTHORIZATION, bearer);
        if let Some(key) = key {
            request = request.header(idempotency::HEADER, key);
        }
        if let Some(tag) = if_match {
            request = request.header(header::IF_MATCH, tag);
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
            .uri(self.uri(uri))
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
                "/_api/v1/repos/:uid/releases",
                bearer,
                json!({"tag": "v1.0", "title": "First", "notes": "hello"}),
            )
            .await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        for _ in 0..600 {
            let view = body(&self.get("/_api/v1/repos/:uid/releases/v1.0", bearer).await);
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

    /// Makes `alice` the repo's owner and answers what counts against her
    /// quota.
    async fn used_by_alice(&self) -> u64 {
        let backend = self.ctx.backend();
        let (alice, _) = gitquarry_core::auth::access::get_user(backend.as_ref(), &self.ctx.cipher, "alice")
            .await
            .unwrap();
        let owner = OwnerRef::User(alice.unwrap().uid);
        let (mut config, etag) = self.resolved.remote.get_repo_config().await.unwrap();
        config.owner = Some(owner.clone());
        let put = settings::put_repo_config(
            backend.as_ref(),
            self.repo.as_str(),
            &config,
            etag.as_deref(),
            &self.ctx.cipher,
        );
        assert_eq!(put.await.unwrap(), Cas::Ok);
        settings::add_owner_index(backend.as_ref(), &self.ctx.cipher, &owner, &self.repo).await;
        settings::sum_owner_repo_bytes(backend.as_ref(), &self.ctx.cipher, &owner)
            .await
            .unwrap()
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
            "/_api/v1/repos/:uid/releases",
            &bob,
            json!({"tag": "v1.0", "notes": "first cut", "prerelease": true}),
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(
        page.headers[header::LOCATION],
        fx.uri("/_api/v1/repos/:uid/releases/v1.0").as_str()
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
            "/_api/v1/repos/:uid/releases",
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
        json!({"tag": "v1.0/rc1", "target": "main"}),
        json!({"tag": "x".repeat(251), "target": "main"}),
    ] {
        let page = fx.post("/_api/v1/repos/:uid/releases", &bob, request).await;
        assert!(
            matches!(code(&page).as_str(), "invalid_parameter" | "already_exists"),
            "{}",
            page.body
        );
    }
    let page = fx
        .post("/_api/v1/repos/:uid/releases", &bob, json!({"tag": "v1.0"}))
        .await;
    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
    assert_eq!(code(&page), "already_exists");

    // The draft exists only for a request that could publish it: alice owns
    // the repo, but her token only reads.
    let mut seen = Vec::new();
    let mut uri = "/_api/v1/repos/:uid/releases?limit=1".to_string();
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
            Some(cursor) => uri = format!("/_api/v1/repos/:uid/releases?limit=1&cursor={cursor}"),
            None => break,
        }
    }
    seen.sort();
    assert_eq!(seen, ["v1.0", "v2.0"]);
    let listed = body(&fx.get("/_api/v1/repos/:uid/releases", &alice_read).await);
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);
    assert_eq!(listed["items"][0]["tag"], "v1.0");
    let page = fx.get("/_api/v1/repos/:uid/releases/v2.0", &alice_read).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
    let view = body(&fx.get("/_api/v1/repos/:uid/releases/v1.0", &alice_read).await);
    assert_eq!(view["notes"], "first cut");
    assert_eq!(view["can"], json!(["read"]));

    let page = fx
        .call(
            Method::PATCH,
            "/_api/v1/repos/:uid/releases/v2.0",
            &bob,
            Some(json!({"title": "Second", "draft": false})),
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["title"], "Second");
    let view = body(&fx.get("/_api/v1/repos/:uid/releases/v2.0", &alice_read).await);
    assert_eq!(view["draft"], false);
    assert!(view["notes"].as_str().unwrap().contains("second"));

    let page = fx
        .call(Method::DELETE, "/_api/v1/repos/:uid/releases/v2.0", &bob, None, None)
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = fx.get("/_api/v1/repos/:uid/releases/v2.0", &bob).await;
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
            fx.post("/_api/v1/repos/:uid/releases", &bearer, json!({"tag": "v1.0"}))
                .await,
            fx.call(
                Method::PATCH,
                "/_api/v1/repos/:uid/releases/v1.0",
                &bearer,
                Some(json!({"title": "Mine"})),
                None,
            )
            .await,
            fx.call(Method::DELETE, "/_api/v1/repos/:uid/releases/v1.0", &bearer, None, None)
                .await,
            fx.upload(
                "/_api/v1/repos/:uid/releases/v1.0/assets?name=x.bin",
                &bearer,
                b"x".to_vec(),
            )
            .await,
        ] {
            assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
            assert_eq!(code(&page), "forbidden");
        }
        // Reading is what these tokens are for.
        let page = fx.get("/_api/v1/repos/:uid/releases/v1.0", &bearer).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    }
    let view = body(&fx.get("/_api/v1/repos/:uid/releases/v1.0", &bob).await);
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
        fx.get("/_api/v1/repos/:uid/releases", &elsewhere).await,
        fx.get("/_api/v1/repos/:uid/releases/v1.0", &elsewhere).await,
        fx.post("/_api/v1/repos/:uid/releases", &elsewhere, json!({"tag": "v1.0"}))
            .await,
        fx.upload(
            "/_api/v1/repos/:uid/releases/v1.0/assets?name=x.bin",
            &elsewhere,
            b"x".to_vec(),
        )
        .await,
        fx.get("/_api/v1/repos/:uid/releases/v1.0/assets/x.bin", &elsewhere)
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
    let page = fx.get("/_api/v1/repos/:uid/releases", &confined).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    let page = fx
        .post("/_api/v1/repos/:uid/releases", &confined, json!({"tag": "v1.0"}))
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
                "/_api/v1/repos/:uid/releases",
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
    let page = body(&fx.get("/_api/v1/repos/:uid/releases", &bob).await);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);

    let uri = "/_api/v1/repos/:uid/releases/v1.0/assets?name=tool.bin";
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
    let view = body(&fx.get("/_api/v1/repos/:uid/releases/v1.0", &bob).await);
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
            "/_api/v1/repos/:uid/releases?dry_run=true",
            &bob,
            json!({"tag": "v2.0", "target": fx.first, "title": "Try"}),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["title"], "Try");
    assert_eq!(body(&page)["tag_created"], true);
    assert_eq!(fx.tag("v2.0").await, None);
    let page = body(&fx.get("/_api/v1/repos/:uid/releases", &bob).await);
    assert_eq!(page["items"], json!([]));

    fx.release_v1(&bob).await;
    let page = fx
        .call(
            Method::PATCH,
            "/_api/v1/repos/:uid/releases/v1.0?dry_run=true",
            &bob,
            Some(json!({"title": "Renamed", "draft": true})),
            None,
        )
        .await;
    assert_eq!(body(&page)["title"], "Renamed", "{}", page.body);
    let page = fx
        .upload(
            "/_api/v1/repos/:uid/releases/v1.0/assets?name=tool.bin&dry_run=true",
            &bob,
            b"bytes".to_vec(),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["size"], 5);
    let archive = body(&fx.get("/_api/v1/repos/:uid/releases/v1.0", &bob).await)["assets"][0]["name"]
        .as_str()
        .unwrap()
        .to_string();
    let page = fx
        .call(
            Method::DELETE,
            &format!("/_api/v1/repos/:uid/releases/v1.0/assets/{archive}?dry_run=true"),
            &bob,
            None,
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = fx
        .call(
            Method::DELETE,
            "/_api/v1/repos/:uid/releases/v1.0?dry_run=true",
            &bob,
            None,
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    let view = body(&fx.get("/_api/v1/repos/:uid/releases/v1.0", &bob).await);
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
            "/_api/v1/repos/:uid/releases/v1.0/assets?name=notes.txt",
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
    let url = fx.uri("/_api/v1/repos/:uid/releases/v1.0/assets/notes.txt");
    assert_eq!(page.headers[header::LOCATION], url.as_str());
    assert_eq!(asset["download_url"], url);

    let page = fx.get(&url, &alice_read).await;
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
            "/_api/v1/repos/:uid/releases/v1.0/assets?name=notes.txt",
            &bob,
            b"other".to_vec(),
        )
        .await;
    assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
    assert_eq!(code(&page), "already_exists");

    let page = fx
        .call(
            Method::DELETE,
            "/_api/v1/repos/:uid/releases/v1.0/assets/notes.txt",
            &bob,
            None,
            None,
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = fx.get(&url, &bob).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);

    let entries = audit::list_recent(&fx.ctx.backend, &fx.ctx.cipher).await.unwrap();
    for action in ["release.asset.add", "release.asset.remove"] {
        assert!(
            entries.iter().any(|e| e.action == action
                && e.target == "alice/proj@v1.0"
                && e.detail
                    .as_deref()
                    .is_some_and(|detail| detail.starts_with("by=token:") && detail.ends_with(" notes.txt"))),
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
        .uri(fx.uri("/_api/v1/repos/:uid/releases/v1.0/assets?name=huge.bin"))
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

    let view = body(&fx.get("/_api/v1/repos/:uid/releases/v1.0", &bob).await);
    assert_eq!(view["assets"].as_array().unwrap().len(), 2);
    assert_eq!(fx.asset_objects().await, before);
}

#[tokio::test]
async fn a_dry_run_upload_checks_the_declared_size() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let dry = "/_api/v1/repos/:uid/releases/v1.0/assets?name=tool.bin&dry_run=true";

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

/// The owner's live release assets count toward their quota: an upload that
/// would fit beside the packs and LFS objects alone is refused, dry run and
/// real, with nothing stored, while one that fits beside the assets too lands.
#[tokio::test]
async fn an_upload_that_fits_only_without_the_release_assets_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let remote = &fx.resolved.remote;
    let (mut release, etag) = remote.get_release("v1.0").await.unwrap();
    release.assets.push(AssetMeta {
        filename: "big.bin".to_string(),
        size: 10_000,
        sha256: "0".repeat(64),
        uploaded_at: String::new(),
        uploaded_by: "alice".to_string(),
        signature: None,
        signature_verified: false,
        object: Some("big-object".to_string()),
    });
    assert_eq!(remote.put_release(&release, etag.as_deref()).await.unwrap(), Cas::Ok);
    let used = fx.used_by_alice().await;
    let (config, _) = remote.get_repo_config().await.unwrap();
    assert!(used >= config.pack_bytes + config.lfs_bytes + 10_000, "{used}");
    let _ = domain::user::set_storage_quota(&fx.ctx, "alice", Some(used + 3), Locale::En)
        .await
        .unwrap();
    let before = fx.asset_objects().await;
    let upload = "/_api/v1/repos/:uid/releases/v1.0/assets";

    let page = fx
        .upload(&format!("{upload}?name=tool.bin&dry_run=true&size=4"), &bob, Vec::new())
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(code(&page), "forbidden");
    let page = fx
        .upload(&format!("{upload}?name=tool.bin"), &bob, b"tool".to_vec())
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert_eq!(code(&page), "forbidden");
    assert!(body(&page)["hint"].is_string());
    assert_eq!(fx.asset_objects().await, before);

    let page = fx.upload(&format!("{upload}?name=ok.bin"), &bob, b"ok!".to_vec()).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
}

/// An empty file takes no room, so an owner over the quota may still have one.
#[tokio::test]
async fn an_empty_upload_is_admitted_with_the_owner_over_the_quota() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let used = fx.used_by_alice().await;
    assert!(used > 1, "{used}");
    let _ = domain::user::set_storage_quota(&fx.ctx, "alice", Some(1), Locale::En)
        .await
        .unwrap();
    let upload = "/_api/v1/repos/:uid/releases/v1.0/assets";

    let page = fx.upload(&format!("{upload}?name=one.bin"), &bob, b"1".to_vec()).await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    // Nothing tells the size of the file.
    let page = fx
        .upload(&format!("{upload}?name=any.bin&dry_run=true"), &bob, Vec::new())
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);

    let page = fx
        .upload(
            &format!("{upload}?name=empty.bin&dry_run=true&size=0"),
            &bob,
            Vec::new(),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let page = fx.upload(&format!("{upload}?name=empty.bin"), &bob, Vec::new()).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
}

/// Each would fit alone. While the first one's bytes are on their way to the
/// bucket nothing there counts them yet; once it landed it counts once.
#[tokio::test]
async fn uploads_at_the_same_time_do_not_go_over_the_quota_together() {
    let dir = tempfile::tempdir().unwrap();
    let mut held = None;
    let fx = fixture_over(dir.path(), |backend| {
        let writes = HeldWrite::over(backend);
        held = Some(Arc::clone(&writes));
        writes
    })
    .await;
    let held = held.unwrap();
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let used = fx.used_by_alice().await;
    let _ = domain::user::set_storage_quota(&fx.ctx, "alice", Some(used + 7), Locale::En)
        .await
        .unwrap();
    let upload = |name: &str, bytes: &[u8]| {
        let uri = format!("/_api/v1/repos/:uid/releases/v1.0/assets?name={name}");
        let (fx, bob, bytes) = (&fx, &bob, bytes.to_vec());
        async move { fx.upload(&uri, bob, bytes).await }
    };

    held.arm("-one.bin");
    let both = async {
        tokio::join!(upload("one.bin", b"four"), async {
            held.reached().await;
            let second = upload("two.bin", b"four").await;
            held.let_go();
            second
        })
    };
    let (first, second) = tokio::time::timeout(Duration::from_secs(60), both).await.unwrap();

    assert_eq!(first.status, StatusCode::CREATED, "{}", first.body);
    assert_eq!(second.status, StatusCode::FORBIDDEN, "{}", second.body);
    let page = upload("three.bin", b"ok!").await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
}

#[tokio::test]
async fn deleting_a_release_deletes_its_assets() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let page = fx
        .upload(
            "/_api/v1/repos/:uid/releases/v1.0/assets?name=tool.bin",
            &bob,
            vec![7; 4096],
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(fx.asset_objects().await.len(), 3);

    let page = fx
        .call(Method::DELETE, "/_api/v1/repos/:uid/releases/v1.0", &bob, None, None)
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["assets"].as_array().unwrap().len(), 3);
    assert_eq!(fx.asset_objects().await, Vec::<String>::new());
    let page = fx.get("/_api/v1/repos/:uid/releases/v1.0/assets/tool.bin", &bob).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
    assert_eq!(fx.tag("v1.0").await.as_deref(), Some(fx.first.as_str()));
}

fn etag(page: &Page) -> String {
    page.headers[header::ETAG].to_str().unwrap().to_string()
}

#[tokio::test]
async fn a_release_answers_in_the_resource_envelope() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let page = fx
        .post(
            "/_api/v1/repos/:uid/releases?dry_run=true",
            &bob,
            json!({"tag": "v1.0"}),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let preview = body(&page);
    assert_eq!(preview["uid"], Value::Null);
    assert_eq!(preview["url"], Value::Null);
    assert_eq!(preview["tag"], "v1.0");
    fx.release_v1(&bob).await;

    let page = fx.get("/_api/v1/repos/:uid/releases/v1.0", &bob).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(etag(&page).starts_with('"'));
    let view = body(&page);
    assert_eq!(view["uid"], "v1.0");
    assert_eq!(view["tag"], "v1.0");
    assert_eq!(
        view["url"],
        format!("http://gq.example:8080/_api/v1/repos/{}/releases/v1.0", fx.repo)
    );
    let created = view["created_at"].as_str().unwrap();
    assert!(created.len() == 20 && created.ends_with('Z'), "{created}");
    assert_eq!(view["updated_at"], Value::Null);
    assert_eq!(view["permission"], "developer");
    assert_eq!(view["can"], json!(["read", "write"]));
    assert_eq!(page.body.matches("\"created_at\"").count(), 1, "{}", page.body);

    let listed = body(&fx.get("/_api/v1/repos/:uid/releases", &bob).await);
    let item = &listed["items"][0];
    assert_eq!(item["uid"], "v1.0");
    assert_eq!(item["url"], view["url"]);
    assert_eq!(item["created_at"], view["created_at"]);
    assert_eq!(item["asset_count"], 2);
    let reader = body(
        &fx.get("/_api/v1/repos/:uid/releases/v1.0", &fx.token("carol", READ).await)
            .await,
    );
    assert_eq!(reader["permission"], "reporter");
    assert_eq!(reader["can"], json!(["read"]));
}

#[tokio::test]
async fn if_match_applies_a_release_write_only_to_the_version_read() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let release = "/_api/v1/repos/:uid/releases/v1.0";

    let read = etag(&fx.get(release, &bob).await);
    assert_eq!(
        etag(&fx.get(release, &bob).await),
        read,
        "the same version, the same tag"
    );
    let page = fx
        .call(Method::PATCH, release, &bob, Some(json!({"notes": "changed"})), None)
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let current = etag(&fx.get(release, &bob).await);
    assert_ne!(current, read);

    for (method, payload) in [(Method::PATCH, Some(json!({"title": "Stale"}))), (Method::DELETE, None)] {
        let page = fx.call_if(method, release, &bob, payload, None, Some(&read)).await;
        assert_eq!(page.status, StatusCode::PRECONDITION_FAILED, "{}", page.body);
        assert_eq!(code(&page), "precondition_failed");
    }
    let view = body(&fx.get(release, &bob).await);
    assert_eq!(view["title"], "First");

    let page = fx
        .call_if(
            Method::PATCH,
            release,
            &bob,
            Some(json!({"title": "Fresh"})),
            None,
            Some(&current),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["title"], "Fresh");
    let page = fx.call_if(Method::DELETE, release, &bob, None, None, Some("*")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(fx.get(release, &bob).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_tag_holding_a_slash_is_one_encoded_segment() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;

    let page = fx
        .post(
            "/_api/v1/repos/:uid/releases",
            &bob,
            json!({"tag": "v1/rc1", "target": "main"}),
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let encoded = fx.uri("/_api/v1/repos/:uid/releases/v1%2Frc1");
    assert_eq!(page.headers[header::LOCATION], encoded.as_str());
    assert_eq!(fx.tag("v1/rc1").await.as_deref(), Some(fx.main.as_str()));

    let page = fx.get(&encoded, &bob).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(body(&page)["tag"], "v1/rc1");
    assert_eq!(body(&page)["uid"], "v1/rc1");
    let raw = fx.get("/_api/v1/repos/:uid/releases/v1/rc1", &bob).await;
    assert_eq!(raw.status, StatusCode::NOT_FOUND, "{}", raw.body);

    let page = fx
        .upload(
            "/_api/v1/repos/:uid/releases/v1%2Frc1/assets?name=my%20tool.bin",
            &bob,
            b"tool".to_vec(),
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let url = body(&page)["download_url"].as_str().unwrap().to_string();
    assert_eq!(url, format!("{encoded}/assets/my%20tool.bin"));
    let page = fx.get(&url, &bob).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(page.body, "tool");
}

#[tokio::test]
async fn a_malformed_or_missing_tag_answers_as_one_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let reference = fx.get("/_api/v1/repos/:uid/releases/v9.9", &bob).await;
    assert_eq!(reference.status, StatusCode::NOT_FOUND);
    assert_eq!(code(&reference), "not_found");
    let asset_reference = fx.get("/_api/v1/repos/:uid/releases/v9.9/assets/x.bin", &bob).await;
    assert_eq!(asset_reference.status, StatusCode::NOT_FOUND);
    assert_eq!(code(&asset_reference), "not_found");

    for tag in ["v3%5E0", "..", ".hidden", "v1.lock", "v1%2F", "%2Fv1", "a%20b", "v9.9"] {
        let release = format!("/_api/v1/repos/:uid/releases/{tag}");
        for page in [
            fx.get(&release, &bob).await,
            fx.call(Method::PATCH, &release, &bob, Some(json!({"title": "x"})), None)
                .await,
            fx.call(Method::DELETE, &release, &bob, None, None).await,
            fx.upload(&format!("{release}/assets?name=x.bin"), &bob, b"x".to_vec())
                .await,
        ] {
            assert_eq!(page.status, StatusCode::NOT_FOUND, "{tag}: {}", page.body);
            assert_eq!(page.body, reference.body, "{tag}");
        }
        for page in [
            fx.get(&format!("{release}/assets/x.bin"), &bob).await,
            fx.call(Method::DELETE, &format!("{release}/assets/x.bin"), &bob, None, None)
                .await,
        ] {
            assert_eq!(page.status, StatusCode::NOT_FOUND, "{tag}: {}", page.body);
            assert_eq!(page.body, asset_reference.body, "{tag}");
        }
    }

    // The repo and the token are checked first: a token that doesn't name
    // the repo learns nothing about the tag.
    let other = gitquarry_core::domain::repo::create(&fx.ctx, "alice/other", None, None, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap()
        .uid;
    let elsewhere = fx.token_on("alice", WRITE, &other, &[]).await;
    let repo_reference = fx.get("/_api/v1/repos/:uid/releases/v1.0", &elsewhere).await;
    assert_eq!(code(&repo_reference), "not_found");
    assert_ne!(repo_reference.body, reference.body);
    let page = fx.get("/_api/v1/repos/:uid/releases/v3%5E0", &elsewhere).await;
    assert_eq!(page.body, repo_reference.body);
}

#[tokio::test]
async fn asset_names_in_the_path_are_checked_as_on_upload() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let assets = "/_api/v1/repos/:uid/releases/v1.0/assets";
    let page = fx
        .upload(&format!("{assets}?name=notes.txt"), &bob, b"hi".to_vec())
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);

    for name in ["", "a%2Fb", "a%5Cb", "%22q%22", "a%0Ab", "..", "%20%20"] {
        let page = fx.upload(&format!("{assets}?name={name}"), &bob, b"x".to_vec()).await;
        assert_eq!(page.status, StatusCode::BAD_REQUEST, "{name:?}: {}", page.body);
        assert_eq!(code(&page), "invalid_parameter");
    }

    let reference = fx.get(&format!("{assets}/missing.bin"), &bob).await;
    assert_eq!(reference.status, StatusCode::NOT_FOUND);
    for name in [
        "..",
        "%2E%2E",
        "a%2Fb",
        "a%5Cb",
        "%22q%22",
        "a%0Ab",
        "%20notes.txt",
        "notes.txt%20",
    ] {
        for page in [
            fx.get(&format!("{assets}/{name}"), &bob).await,
            fx.call(Method::DELETE, &format!("{assets}/{name}"), &bob, None, None)
                .await,
        ] {
            assert_eq!(page.status, StatusCode::NOT_FOUND, "{name}: {}", page.body);
            assert_eq!(page.body, reference.body, "{name}");
        }
    }
    let page = fx.get(&format!("{assets}/notes.txt"), &bob).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert_eq!(page.body, "hi");
}

#[tokio::test]
async fn an_unknown_or_malformed_uid_answers_as_a_repo_the_token_cannot_read() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let reference = fx.get("/_api/v1/repos/not-a-uid/releases", &bob).await;
    assert_eq!(reference.status, StatusCode::NOT_FOUND);
    for repo in [Uid::new().to_string(), fx.repo.to_string().to_uppercase()] {
        for page in [
            fx.get(&format!("/_api/v1/repos/{repo}/releases"), &bob).await,
            fx.get(&format!("/_api/v1/repos/{repo}/releases/v1.0"), &bob).await,
            fx.post(&format!("/_api/v1/repos/{repo}/releases"), &bob, json!({"tag": "v1.0"}))
                .await,
            fx.get(&format!("/_api/v1/repos/{repo}/releases/v1.0/assets/x.bin"), &bob)
                .await,
        ] {
            assert_eq!(page.status, StatusCode::NOT_FOUND, "{repo}: {}", page.body);
            assert_eq!(page.body, reference.body, "{repo}");
        }
    }
}

#[tokio::test]
async fn the_name_addressed_release_routes_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    for (method, op) in [
        (Method::GET, "list"),
        (Method::GET, "view"),
        (Method::POST, "create"),
        (Method::PATCH, "edit"),
        (Method::DELETE, "delete"),
        (Method::POST, "assets/upload"),
        (Method::GET, "assets/download"),
        (Method::DELETE, "assets/delete"),
    ] {
        let uri = format!("/_api/v1/releases/{op}/alice/proj?tag=v1.0&name=x.bin");
        let page = fx.call(method, &uri, &bob, Some(json!({"tag": "v2.0"})), None).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{uri}: {}", page.body);
        assert_eq!(code(&page), "not_found");
    }
    let listed = body(&fx.get("/_api/v1/repos/:uid/releases", &bob).await);
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);
}

/// The real backend, except that while `left` is above zero each CAS write
/// over an existing release record first lets another writer append an
/// asset to that record, as the source-archive task a create spawns does.
/// The write it interrupts then loses its CAS every time, on demand rather
/// than by timing.
#[derive(Debug)]
struct Interloper {
    inner: Arc<dyn Backend>,
    left: Arc<AtomicU32>,
}

#[async_trait::async_trait]
impl Backend for Interloper {
    async fn get(&self, key: &str) -> anyhow::Result<(Vec<u8>, Option<String>)> {
        self.inner.get(key).await
    }

    async fn put_cas(&self, key: &str, body: Vec<u8>, expected_etag: Option<&str>) -> anyhow::Result<Cas> {
        let release_record = key.contains("/releases/") && key.ends_with("/meta.json");
        if release_record
            && expected_etag.is_some()
            && self
                .left
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
        {
            let cipher = gitquarry_test_support::cipher();
            let (mut release, etag) = get_json::<ReleaseMeta>(self.inner.as_ref(), key, &cipher).await?;
            release.assets.push(AssetMeta {
                filename: format!("other-{}.bin", release.assets.len()),
                size: 0,
                sha256: String::new(),
                uploaded_at: String::new(),
                uploaded_by: "alice".to_string(),
                signature: None,
                signature_verified: false,
                object: None,
            });
            let cas = put_json(self.inner.as_ref(), key, &release, etag.as_deref(), &cipher).await?;
            assert_eq!(cas, Cas::Ok, "the interloper's own write");
        }
        self.inner.put_cas(key, body, expected_etag).await
    }

    async fn delete(&self, key: &str) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete(key).await
    }

    async fn delete_many(&self, keys: &[String]) -> anyhow::Result<s3db::DeleteOutcome> {
        self.inner.delete_many(keys).await
    }

    async fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<(String, u64)>> {
        self.inner.list_prefix(prefix).await
    }

    async fn get_range(&self, key: &str, offset: u64, len: u64) -> anyhow::Result<Vec<u8>> {
        self.inner.get_range(key, offset, len).await
    }

    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> anyhow::Result<s3db::ListPage> {
        self.inner.list_page(prefix, after, limit).await
    }

    async fn put_stream(&self, key: &str, source: &Path) -> anyhow::Result<()> {
        self.inner.put_stream(key, source).await
    }

    async fn get_stream(&self, key: &str, dest: &Path) -> anyhow::Result<()> {
        self.inner.get_stream(key, dest).await
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// [`fixture`] over an [`Interloper`], with `v1.0` released and its source
/// archives in place, and `bob`'s write token. The interloper stays idle
/// until a test raises its counter.
async fn contended(dir: &Path) -> (Fixture, Arc<AtomicU32>, String) {
    let left = Arc::new(AtomicU32::new(0));
    let interloper_left = Arc::clone(&left);
    let fx = fixture_over(dir, move |inner| {
        Arc::new(Interloper {
            inner,
            left: interloper_left,
        })
    })
    .await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    (fx, left, bob)
}

fn asset_names(view: &Value) -> Vec<String> {
    view["assets"]
        .as_array()
        .unwrap_or_else(|| panic!("no assets in {view}"))
        .iter()
        .map(|a| a["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn an_upload_lands_when_another_writer_changes_the_release_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let (fx, left, bob) = contended(dir.path()).await;
    let release = "/_api/v1/repos/:uid/releases/v1.0";

    left.store(2, Ordering::SeqCst);
    let page = fx
        .upload(&format!("{release}/assets?name=tool.bin"), &bob, b"tool".to_vec())
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert_eq!(left.load(Ordering::SeqCst), 0, "both interruptions were hit");
    let names = asset_names(&body(&fx.get(release, &bob).await));
    assert_eq!(names.len(), 5, "{names:?}");
    assert!(names.contains(&"other-2.bin".to_string()), "{names:?}");
    assert!(names.contains(&"other-3.bin".to_string()), "{names:?}");
    assert_eq!(names.last().map(String::as_str), Some("tool.bin"), "{names:?}");
    let page = fx.get(&format!("{release}/assets/tool.bin"), &bob).await;
    assert_eq!(page.body, "tool");
    assert_eq!(
        fx.asset_objects()
            .await
            .iter()
            .filter(|k| k.ends_with("-tool.bin"))
            .count(),
        1,
        "the bytes are stored once, under the name the record lists"
    );
}

#[tokio::test]
async fn an_edit_or_asset_delete_lands_when_another_writer_changes_the_release_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let (fx, left, bob) = contended(dir.path()).await;
    let release = "/_api/v1/repos/:uid/releases/v1.0";
    let archive = asset_names(&body(&fx.get(release, &bob).await))[0].clone();

    left.store(1, Ordering::SeqCst);
    let page = fx
        .call(Method::PATCH, release, &bob, Some(json!({"title": "Renamed"})), None)
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let view = body(&fx.get(release, &bob).await);
    assert_eq!(view["title"], "Renamed");
    assert_eq!(asset_names(&view).len(), 3, "the other writer's asset stays");

    left.store(1, Ordering::SeqCst);
    let page = fx
        .call(Method::DELETE, &format!("{release}/assets/{archive}"), &bob, None, None)
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let names = asset_names(&body(&fx.get(release, &bob).await));
    assert!(!names.contains(&archive), "{names:?}");
    assert_eq!(names.len(), 3, "{names:?}");
}

#[tokio::test]
async fn an_if_match_edit_raced_by_another_writer_fails_its_precondition() {
    let dir = tempfile::tempdir().unwrap();
    let (fx, left, bob) = contended(dir.path()).await;
    let release = "/_api/v1/repos/:uid/releases/v1.0";
    let read = etag(&fx.get(release, &bob).await);

    left.store(1, Ordering::SeqCst);
    let page = fx
        .call_if(
            Method::PATCH,
            release,
            &bob,
            Some(json!({"title": "Stale"})),
            None,
            Some(&read),
        )
        .await;
    assert_eq!(page.status, StatusCode::PRECONDITION_FAILED, "{}", page.body);
    assert_eq!(code(&page), "precondition_failed");
    assert_eq!(body(&fx.get(release, &bob).await)["title"], "First");
}

#[tokio::test]
async fn a_write_that_keeps_losing_the_race_is_an_edit_conflict_and_stores_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (fx, left, bob) = contended(dir.path()).await;
    let release = "/_api/v1/repos/:uid/releases/v1.0";
    let archive = asset_names(&body(&fx.get(release, &bob).await))[0].clone();

    left.store(u32::MAX, Ordering::SeqCst);
    let pages = [
        fx.upload(&format!("{release}/assets?name=late.bin"), &bob, b"late".to_vec())
            .await,
        fx.call(Method::PATCH, release, &bob, Some(json!({"title": "Late"})), None)
            .await,
        fx.call(Method::DELETE, &format!("{release}/assets/{archive}"), &bob, None, None)
            .await,
    ];
    left.store(0, Ordering::SeqCst);
    for page in pages {
        assert_eq!(page.status, StatusCode::CONFLICT, "{}", page.body);
        assert_eq!(code(&page), "edit_conflict");
    }
    let view = body(&fx.get(release, &bob).await);
    assert_eq!(view["title"], "First");
    let names = asset_names(&view);
    assert!(names.contains(&archive), "{names:?}");
    assert!(!names.contains(&"late.bin".to_string()), "{names:?}");
    assert!(
        fx.asset_objects().await.iter().all(|k| !k.ends_with("-late.bin")),
        "the losing upload's bytes are deleted"
    );
}

#[tokio::test]
async fn an_asset_uploaded_right_after_the_create_lands_beside_the_source_archives() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    let tags: Vec<String> = (0..10).map(|i| format!("v2.{i}")).collect();
    for tag in &tags {
        let page = fx
            .post(
                "/_api/v1/repos/:uid/releases",
                &bob,
                json!({"tag": tag, "target": "main"}),
            )
            .await;
        assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
        let page = fx
            .upload(
                &format!("/_api/v1/repos/:uid/releases/{tag}/assets?name=tool.bin"),
                &bob,
                b"tool".to_vec(),
            )
            .await;
        assert_eq!(page.status, StatusCode::CREATED, "{tag}: {}", page.body);
    }
    for tag in &tags {
        let mut names = Vec::new();
        for _ in 0..600 {
            // Read past the API so the wait spends none of the token's rate.
            let release = gitquarry_core::domain::release::get(&fx.resolved, tag, true, Locale::En)
                .await
                .unwrap();
            names = release.assets.into_iter().map(|a| a.filename).collect::<Vec<_>>();
            if names.len() == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(names.len(), 3, "{tag}: the upload and both source archives: {names:?}");
        assert!(names.contains(&"tool.bin".to_string()), "{tag}: {names:?}");
    }
}

/// The release lists it no more, so the audit trail says so, but its bytes stay.
#[tokio::test]
async fn a_deleted_asset_the_bucket_keeps_is_not_answered_as_done() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture_over(dir.path(), |inner| Undeletable::over(inner, "repos/")).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let release = "/_api/v1/repos/:uid/releases/v1.0";
    let archive = asset_names(&body(&fx.get(release, &bob).await))[0].clone();

    let page = fx
        .call(Method::DELETE, &format!("{release}/assets/{archive}"), &bob, None, None)
        .await;

    assert_eq!(page.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", page.body);
    let told = body(&page);
    assert!(
        told["message"].as_str().unwrap().contains("the bucket kept its bytes"),
        "{told}"
    );
    assert!(
        told["hint"].as_str().unwrap().contains("gitquarry fsck --apply"),
        "{told}"
    );
    assert!(!asset_names(&body(&fx.get(release, &bob).await)).contains(&archive));
    let audited = audit::list_recent(&fx.ctx.backend(), &fx.ctx.cipher).await.unwrap();
    let removed = |entry: &&audit::AuditEntry| entry.action == "release.asset.remove";
    assert_eq!(audited.iter().filter(removed).count(), 1, "{audited:?}");
}

/// An archived repo is read-only for its releases as it is for a push
/// (#1167): whatever is asked, dry run included, is refused with `forbidden`,
/// and what was already answered under a key is answered again.
#[tokio::test]
async fn an_archived_repo_takes_no_release_change() {
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let releases = "/_api/v1/repos/:uid/releases";
    let upload = format!("{releases}/v1.0/assets?name=tool.bin");
    let first = fx.upload_keyed(&upload, &bob, b"tool".to_vec(), Some("tool")).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.body);
    let before = fx.get(&format!("{releases}/v1.0"), &bob).await.body;
    let objects = fx.asset_objects().await;
    gitquarry_test_support::set_archived(&fx.ctx, &fx.resolved, true).await;

    let new = json!({"tag": "v2.0", "target": fx.main, "title": "Second"});
    let mut accepted = Vec::new();
    for dry_run in [true, false] {
        let query = if dry_run { "?dry_run=true" } else { "" };
        let more = if dry_run { "&dry_run=true" } else { "" };
        let v1 = format!("{releases}/v1.0{query}");
        let answers = [
            (
                "create",
                fx.post(&format!("{releases}{query}"), &bob, new.clone()).await,
            ),
            (
                "edit",
                fx.call(Method::PATCH, &v1, &bob, Some(json!({"title": "Renamed"})), None)
                    .await,
            ),
            (
                "upload",
                fx.upload(&format!("{releases}/v1.0/assets?name=x.bin{more}"), &bob, b"x".to_vec())
                    .await,
            ),
            (
                "asset delete",
                fx.call(
                    Method::DELETE,
                    &format!("{releases}/v1.0/assets/tool.bin{query}"),
                    &bob,
                    None,
                    None,
                )
                .await,
            ),
            ("delete", fx.call(Method::DELETE, &v1, &bob, None, None).await),
        ];
        for (what, page) in answers {
            if page.status != StatusCode::FORBIDDEN {
                accepted.push(format!("{what} (dry run: {dry_run}): {}", page.status));
                continue;
            }
            assert_eq!(code(&page), "forbidden", "{what}: {}", page.body);
            assert!(page.body.contains("archived"), "{what}: {}", page.body);
        }
    }
    assert!(accepted.is_empty(), "not refused: {accepted:?}");
    assert_eq!(fx.tag("v2.0").await, None);
    assert_eq!(fx.asset_objects().await, objects);
    assert_eq!(fx.get(&format!("{releases}/v1.0"), &bob).await.body, before);

    let replayed = fx.upload_keyed(&upload, &bob, b"tool".to_vec(), Some("tool")).await;
    assert_eq!(replayed.status, StatusCode::CREATED, "{}", replayed.body);

    gitquarry_test_support::set_archived(&fx.ctx, &fx.resolved, false).await;
    let page = fx.post(releases, &bob, new).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
}

/// The API's gate may have read the config before the repo was archived, so
/// the domain refuses too.
#[tokio::test]
async fn the_domain_refuses_release_changes_on_an_archived_repo() {
    use gitquarry_core::domain::release::{self, NewAsset, ReleaseEdit};
    let dir = tempfile::tempdir().unwrap();
    let fx = fixture(dir.path()).await;
    let bob = fx.token("bob", WRITE).await;
    fx.release_v1(&bob).await;
    let page = fx
        .upload(
            "/_api/v1/repos/:uid/releases/v1.0/assets?name=tool.bin",
            &bob,
            b"tool".to_vec(),
        )
        .await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let (ctx, repo) = (&fx.ctx, &fx.resolved);
    gitquarry_test_support::set_archived(ctx, repo, true).await;

    let file = dir.path().join("x.bin");
    std::fs::write(&file, b"x").unwrap();
    let en = Locale::En;
    let asset = NewAsset {
        tag: "v1.0",
        filename: "x.bin",
        source: &file,
        size: 1,
        sha256: &hex(&Sha256::digest(b"x")),
        uploaded_by: "bob",
        signature: None,
        locale: en,
    };
    let edit = ReleaseEdit {
        title: Some("Renamed"),
        ..Default::default()
    };
    let results = [
        (
            "plan",
            release::plan_tag(ctx, repo, "v2.0", Some(&fx.main), en).await.err(),
        ),
        (
            "create",
            release::create(ctx, repo, "v1.0", "t", "n", false, false, "bob", en)
                .await
                .err(),
        ),
        ("update", release::update(repo, "v1.0", &edit, en).await.err()),
        (
            "edit",
            release::edit(repo, "v1.0", "t", "n", false, false, en).await.err(),
        ),
        ("add asset", release::add_asset(ctx, repo, asset).await.err()),
        (
            "remove asset",
            release::remove_asset(repo, "v1.0", "tool.bin", en).await.err(),
        ),
        ("delete", release::delete(repo, "v1.0").await.err()),
    ];
    let accepted: Vec<_> = results
        .iter()
        .filter(|(_, err)| !err.as_ref().is_some_and(|e| e.to_string().contains("archiv")))
        .collect();
    assert!(accepted.is_empty(), "not refused: {accepted:?}");
    let (stored, _) = repo.remote.get_release("v1.0").await.unwrap();
    assert_eq!((stored.title.as_str(), stored.assets.len()), ("First", 3));
}

/// Creating the release's tag is creating a tag: a protected name takes an owner,
/// and a token that reaches as far as one.
#[tokio::test]
async fn a_release_creates_a_protected_tag_only_for_an_owner_by_a_token_that_reaches_that_far() {
    let dir = tempfile::tempdir().unwrap();
    let f = fixture(dir.path()).await;
    let owner = gitquarry_core::domain::repo::resolve_owner_ref(&f.ctx, "alice")
        .await
        .unwrap();
    let (mut config, etag) = f.resolved.remote.get_repo_config().await.unwrap();
    config.owner = owner;
    config.protected_tags = ["v2".to_string(), "v1.0".to_string()].into();
    let _ = settings::put_repo_config(
        f.ctx.backend().as_ref(),
        f.repo.as_str(),
        &config,
        etag.as_deref(),
        &f.ctx.cipher,
    )
    .await
    .unwrap();
    let (alice, _) = gitquarry_core::auth::access::get_user(f.ctx.backend().as_ref(), &f.ctx.cipher, "alice")
        .await
        .unwrap();
    let grant = ApiGrant {
        scopes: WRITE.iter().copied().collect(),
        ..ApiGrant::default()
    };
    let repos = BTreeMap::from([(f.repo.clone(), Permission::Developer)]);
    let made = domain::pat::create_api(&f.ctx, &alice.unwrap().uid, "capped", repos, grant, Lifetime::Default).await;
    let capped = format!("Bearer {}", made.unwrap().unwrap().1);
    let releases = "/_api/v1/repos/:uid/releases";
    let new = json!({"tag": "v2", "target": "main"});

    for (bearer, why) in [
        (f.token("bob", WRITE).await, "only an owner can create it"),
        (capped.clone(), "this token's ceiling is lower"),
    ] {
        for query in ["?dry_run=true", ""] {
            let page = f.post(&format!("{releases}{query}"), &bearer, new.clone()).await;
            assert_eq!(page.status, StatusCode::FORBIDDEN, "{why}{query}: {}", page.body);
            assert!(page.body.contains(why), "{why}{query}: {}", page.body);
        }
    }
    let (manifest, _) = f.resolved.remote.get_latest_manifest().await.unwrap();
    assert!(!manifest.refs.contains_key("refs/tags/v2"));

    // The tag is there and doesn't move.
    let page = f.post(releases, &capped, json!({"tag": "v1.0"})).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    let page = f.post(releases, &f.token("alice", WRITE).await, new).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
}
