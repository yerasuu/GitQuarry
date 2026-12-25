//! Git and LFS over HTTP under a name the repo had before a move: a reader is
//! sent to the new one, a push is refused, and whoever can't see the repo gets
//! what a name nobody ever had gets.

use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_i18n::Locale;
use gitquarry_test_support::PASSWORD;

use axum::http::{StatusCode, header};
use std::net::SocketAddr;
use std::sync::Arc;

const OLD: &str = "alice/proj";
const NEW: &str = "bob/moved";
/// A name no repo ever had.
const NEVER: &str = "alice/never";
const LFS_JSON: &str = "application/vnd.git-lfs+json";
const FETCH_REFS: &str = "info/refs?service=git-upload-pack";
const PUSH_REFS: &str = "info/refs?service=git-receive-pack";

struct Server {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    base: String,
    /// Follows no redirect, so a test sees the one the server sent.
    client: reqwest::Client,
}

impl Server {
    /// A server of the git middleware alone, whose `visibility` repo [`OLD`]
    /// was moved to [`NEW`]. `rita` reads it by a grant, `eve` has no access.
    async fn with_moved_repo(visibility: Visibility) -> Server {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
        let mut uids = Vec::new();
        for name in ["alice", "bob", "rita", "eve"] {
            gitquarry_test_support::user(&ctx, name, false).await;
            let (user, _etag) = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, name)
                .await
                .unwrap();
            uids.push(user.unwrap().uid);
        }
        let alice = OwnerRef::User(uids[0].clone());
        let bob = OwnerRef::User(uids[1].clone());
        let created = repo::create(&ctx, OLD, None, Some(alice), None, visibility)
            .await
            .unwrap()
            .unwrap();
        let _ = repo::set_permission(&ctx, &created.uid, "rita", Some(Permission::Reporter), Locale::En)
            .await
            .unwrap();
        repo::rename(&ctx, &created, OLD, NEW, bob, None, Locale::En)
            .await
            .unwrap()
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new()
            .fallback(|| async { StatusCode::IM_A_TEAPOT })
            .layer(axum::middleware::from_fn_with_state(
                Arc::clone(&ctx),
                gitquarry_core::git::http::middleware,
            ));
        tokio::spawn(async move {
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
                .await
                .unwrap();
        });
        Server {
            _dir: dir,
            ctx,
            base: format!("http://{addr}"),
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
        }
    }

    /// Status, `Location` and body of `method /<repo>/<endpoint>` as `user`.
    async fn ask(&self, method: reqwest::Method, repo: &str, endpoint: &str, user: Option<&str>) -> Answer {
        let mut request = self
            .client
            .request(method, format!("{}/{repo}/{endpoint}", self.base))
            .header(header::ACCEPT, LFS_JSON);
        if let Some(user) = user {
            request = request.basic_auth(user, Some(PASSWORD));
        }
        let response = request.send().await.unwrap();
        Answer {
            status: response.status(),
            location: response
                .headers()
                .get(header::LOCATION)
                .map(|v| v.to_str().unwrap().to_string()),
            body: response.text().await.unwrap(),
        }
    }

    async fn get(&self, repo: &str, endpoint: &str, user: Option<&str>) -> Answer {
        self.ask(reqwest::Method::GET, repo, endpoint, user).await
    }
}

#[derive(Debug, PartialEq)]
struct Answer {
    status: StatusCode,
    location: Option<String>,
    body: String,
}

impl Answer {
    fn redirect(&self) -> (StatusCode, Option<&str>) {
        (self.status, self.location.as_deref())
    }
}

#[tokio::test]
async fn a_fetch_under_the_former_name_of_a_public_repo_is_redirected() {
    let server = Server::with_moved_repo(Visibility::Public).await;

    let refs = server.get(OLD, FETCH_REFS, None).await;
    assert_eq!(
        refs.redirect(),
        (
            StatusCode::MOVED_PERMANENTLY,
            Some("/bob/moved/info/refs?service=git-upload-pack")
        )
    );
    let with_suffix = server.get("alice/proj.git", FETCH_REFS, None).await;
    assert_eq!(with_suffix.redirect(), refs.redirect());

    // A POST must stay one, which a client may not keep it after a 301.
    let pack = server.ask(reqwest::Method::POST, OLD, "git-upload-pack", None).await;
    assert_eq!(
        pack.redirect(),
        (StatusCode::TEMPORARY_REDIRECT, Some("/bob/moved/git-upload-pack"))
    );
    let batch = server
        .ask(reqwest::Method::POST, OLD, "info/lfs/objects/batch", None)
        .await;
    assert_eq!(
        batch.redirect(),
        (
            StatusCode::TEMPORARY_REDIRECT,
            Some("/bob/moved/info/lfs/objects/batch")
        )
    );
}

#[tokio::test]
async fn git_follows_the_redirect_of_a_fetch() {
    let server = Server::with_moved_repo(Visibility::Public).await;
    let home = tempfile::tempdir().unwrap();

    let out = tokio::process::Command::new("git")
        .args(["ls-remote", &format!("{}/{OLD}", server.base)])
        .env("HOME", home.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "ls-remote failed: {stderr}");
    assert!(stderr.contains("redirecting to"), "git wasn't redirected: {stderr}");
}

#[tokio::test]
async fn a_push_under_the_former_name_is_refused_with_the_new_one() {
    let server = Server::with_moved_repo(Visibility::Public).await;

    for (method, endpoint) in [
        (reqwest::Method::GET, PUSH_REFS),
        (reqwest::Method::POST, "git-receive-pack"),
    ] {
        let answer = server.ask(method, OLD, endpoint, Some("rita")).await;
        assert_eq!(answer.redirect(), (StatusCode::FORBIDDEN, None), "{endpoint}");
        assert!(
            answer.body.contains("moved to 'bob/moved'"),
            "{endpoint}: {}",
            answer.body
        );
    }
}

#[tokio::test]
async fn the_former_name_of_a_private_repo_redirects_only_who_can_read_it() {
    let server = Server::with_moved_repo(Visibility::Private).await;

    let reader = server.get(OLD, FETCH_REFS, Some("rita")).await;
    assert_eq!(
        reader.redirect(),
        (
            StatusCode::MOVED_PERMANENTLY,
            Some("/bob/moved/info/refs?service=git-upload-pack")
        )
    );
    let endpoints = [
        (reqwest::Method::GET, FETCH_REFS),
        (reqwest::Method::GET, PUSH_REFS),
        (reqwest::Method::POST, "git-upload-pack"),
        (reqwest::Method::POST, "git-receive-pack"),
        (reqwest::Method::POST, "info/lfs/objects/batch"),
    ];
    // alice owned the repo under the former name, and bob's namespace isn't
    // hers. Fewer endpoints for her: every answer costs a password check.
    for (user, endpoints) in [
        (None, &endpoints[..]),
        (Some("eve"), &endpoints[..]),
        (Some("alice"), &endpoints[..2]),
    ] {
        for (method, endpoint) in endpoints {
            let moved = server.ask(method.clone(), OLD, endpoint, user).await;
            let never = server.ask(method.clone(), NEVER, endpoint, user).await;
            assert_eq!(moved, never, "{user:?} {endpoint}");
            assert_eq!(moved.location, None, "{user:?} {endpoint}");
            assert!(!moved.body.contains("moved"), "{user:?} {endpoint}: {}", moved.body);
        }
    }
}

#[tokio::test]
async fn the_former_name_of_an_unlisted_repo_redirects_only_who_holds_a_grant() {
    let server = Server::with_moved_repo(Visibility::Unlisted).await;

    let by_link = server.get(NEW, FETCH_REFS, None).await;
    assert_eq!(by_link.status, StatusCode::OK);
    let anonymous = server.get(OLD, FETCH_REFS, None).await;
    assert_eq!(anonymous, server.get(NEVER, FETCH_REFS, None).await);
    let stranger = server.get(OLD, FETCH_REFS, Some("eve")).await;
    assert_eq!(stranger, server.get(NEVER, FETCH_REFS, Some("eve")).await);
    assert_eq!(stranger.location, None);

    let reader = server.get(OLD, FETCH_REFS, Some("rita")).await;
    assert_eq!(reader.status, StatusCode::MOVED_PERMANENTLY);
}

#[tokio::test]
async fn a_new_repo_under_the_former_name_is_served_itself() {
    let server = Server::with_moved_repo(Visibility::Public).await;
    let (alice, _etag) =
        gitquarry_core::auth::access::get_user(server.ctx.backend().as_ref(), &server.ctx.cipher, "alice")
            .await
            .unwrap();
    let alice = OwnerRef::User(alice.unwrap().uid);
    repo::create(&server.ctx, OLD, None, Some(alice), None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();

    let refs = server.get(OLD, FETCH_REFS, None).await;

    assert_eq!(refs.redirect(), (StatusCode::OK, None));
}

/// A client may keep following a 301 it has stored after another repo takes
/// the former name.
#[tokio::test]
async fn a_redirect_from_the_former_name_is_not_to_be_stored() {
    let server = Server::with_moved_repo(Visibility::Public).await;

    let url = format!("{}/{OLD}/{FETCH_REFS}", server.base);
    let response = server.client.get(url).send().await.unwrap();

    assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
}
