//! Drives `git::http::middleware` over a real socket, because it extracts
//! `ConnectInfo` (the anonymous rate limit keys on the peer address), which
//! only `into_make_service_with_connect_info` provides.

use gitquarry_core::app::{AppContext, FederationLink};
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::PASSWORD;

use axum::body::Bytes;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Mirrors `app::LOGIN_MAX_ATTEMPTS`.
const LOGIN_MAX_ATTEMPTS: usize = 5;
/// Mirrors `app::GIT_TOKEN_MAX_FAILURES_PER_CLIENT`.
const TOKEN_MAX_FAILURES_PER_CLIENT: usize = 30;
/// Mirrors `app::GIT_RATE_LIMIT_ANONYMOUS_MAX`.
const GIT_RATE_LIMIT_ANONYMOUS_MAX: usize = 30;

/// Whatever the middleware passes through lands here, so a test can tell
/// "not a git/LFS endpoint" apart from any status the git handler returns.
const PASSTHROUGH: StatusCode = StatusCode::IM_A_TEAPOT;

/// Kept beside the shared `user` because some tests need a password with a
/// colon in it, or none at all.
async fn create_user(ctx: &AppContext, username: &str, password: Option<&str>) {
    gitquarry_core::auth::domain::user::create(
        ctx,
        gitquarry_core::auth::domain::user::NewUser {
            username,
            email: None,
            pubkey: None,
            password_plain: password,
            is_admin: false,
            repos_field: "",
            locale: gitquarry_i18n::Locale::En,
        },
        &mut Vec::new(),
    )
    .await
    .unwrap();
}

async fn create_repo(ctx: &AppContext, full_name: &str, visibility: Visibility) -> Uid {
    let resolved = gitquarry_test_support::repo(ctx, full_name).await;
    let backend = ctx.backend();
    let (mut config, etag) =
        gitquarry_core::storage::settings::get_repo_config(backend.as_ref(), resolved.uid.as_str(), &ctx.cipher)
            .await
            .unwrap();
    config.visibility = visibility;
    let _ = gitquarry_core::storage::settings::put_repo_config(
        backend.as_ref(),
        resolved.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    resolved.uid
}

/// What every git-lfs client accepts, which tells its reads from a browser's.
const LFS_JSON: &str = "application/vnd.git-lfs+json";

/// Returns the base URL of a server that runs only the git middleware over
/// a [`PASSTHROUGH`] fallback.
async fn serve(ctx: Arc<AppContext>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new()
        .fallback(|| async { PASSTHROUGH })
        .layer(axum::middleware::from_fn_with_state(
            ctx,
            gitquarry_core::git::http::middleware,
        ));
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });
    format!("http://{addr}")
}

/// A client whose connections originate from `ip` (any `127.x.y.z` works on
/// Linux loopback), so tests can play distinct anonymous peers.
fn client_from(ip: &str) -> reqwest::Client {
    reqwest::Client::builder()
        .local_address(ip.parse::<IpAddr>().unwrap())
        .build()
        .unwrap()
}

fn upload_pack_refs(client: &reqwest::Client, base: &str, repo: &str) -> reqwest::RequestBuilder {
    client.get(format!("{base}/{repo}/info/refs?service=git-upload-pack"))
}

#[tokio::test]
async fn git_and_lfs_endpoints_are_intercepted_with_the_method_each_expects() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    create_repo(&ctx, "team/proj", Visibility::Private).await;
    let base = serve(ctx).await;
    let client = reqwest::Client::new();
    let oid = "a".repeat(64);

    // Anonymous against a private repo: an intercepted endpoint that
    // resolved `team/proj` answers 401, a wrong method falls through.
    for (path, right, wrong) in [
        (
            "info/refs?service=git-upload-pack".to_string(),
            vec![Method::GET],
            vec![Method::POST],
        ),
        ("git-upload-pack".to_string(), vec![Method::POST], vec![Method::GET]),
        ("git-receive-pack".to_string(), vec![Method::POST], vec![Method::GET]),
        (
            "info/lfs/objects/batch".to_string(),
            vec![Method::POST],
            vec![Method::GET],
        ),
        (
            format!("info/lfs/objects/{oid}"),
            vec![Method::GET, Method::PUT],
            vec![Method::POST],
        ),
        (
            "info/lfs/locks".to_string(),
            vec![Method::GET, Method::POST],
            vec![Method::PUT],
        ),
        (
            "info/lfs/locks/verify".to_string(),
            vec![Method::POST],
            vec![Method::GET],
        ),
        (
            "info/lfs/locks/42/unlock".to_string(),
            vec![Method::POST],
            vec![Method::GET],
        ),
    ] {
        let url = format!("{base}/team/proj/{path}");
        for method in right {
            let request = client.request(method.clone(), &url).header(header::ACCEPT, LFS_JSON);
            let status = request.send().await.unwrap().status();
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        }
        for method in wrong {
            let status = client.request(method.clone(), &url).send().await.unwrap().status();
            assert_eq!(status, PASSTHROUGH, "{method} {path}");
        }
    }

    // Only ever a page's path when read without being git: see
    // `a_page_path_that_ends_like_a_git_one_reaches_the_ui`.
    for path in [
        "/team/proj/blob/main/info/refs",
        "/team/proj",
        "/info/refs",
        "/team/proj/info/lfs/objects/a/b",
        "/team/proj/info/lfs/objects/",
        "/team/proj/info/lfs/locks/42/43/unlock",
    ] {
        let status = client.get(format!("{base}{path}")).send().await.unwrap().status();
        let post_status = client.post(format!("{base}{path}")).send().await.unwrap().status();
        assert_eq!(status, PASSTHROUGH, "GET {path}");
        assert_eq!(post_status, PASSTHROUGH, "POST {path}");
    }
}

#[tokio::test]
async fn info_refs_advertises_the_service_named_anywhere_in_the_query() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    create_repo(&ctx, "acme/demo", Visibility::Public).await;
    let base = serve(ctx).await;
    let client = reqwest::Client::new();

    // The preamble is a pkt-line whose 4-hex-digit length counts its own
    // header: 26 + 4 = 0x1e, 27 + 4 = 0x1f; then a flush-pkt.
    for (query, service, preamble) in [
        (
            "service=git-upload-pack",
            "git-upload-pack",
            &b"001e# service=git-upload-pack\n0000"[..],
        ),
        (
            "a=1&service=git-receive-pack&b=2",
            "git-receive-pack",
            &b"001f# service=git-receive-pack\n0000"[..],
        ),
    ] {
        let resp = client
            .get(format!("{base}/acme/demo/info/refs?{query}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{query}");
        assert_eq!(
            resp.headers()[header::CONTENT_TYPE],
            format!("application/x-{service}-advertisement").as_str()
        );
        let body = resp.bytes().await.unwrap();
        assert!(body.starts_with(preamble), "{query}: {body:?}");
    }

    for url in [
        format!("{base}/acme/demo/info/refs?a=1"),
        format!("{base}/acme/demo/info/refs"),
        format!("{base}/acme/demo/info/refs?service=git-evil"),
    ] {
        let status = client.get(&url).send().await.unwrap().status();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{url}");
    }
}

#[tokio::test]
async fn a_private_repo_asks_for_basic_credentials_when_none_are_usable() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    create_repo(&ctx, "acme/demo", Visibility::Private).await;
    let base = serve(ctx).await;
    let client = reqwest::Client::new();

    // A Bearer token isn't Basic auth, so it counts as no credentials at all.
    for req in [
        upload_pack_refs(&client, &base, "acme/demo"),
        upload_pack_refs(&client, &base, "acme/demo").bearer_auth("abc123"),
        upload_pack_refs(&client, &base, "acme/demo").header(header::AUTHORIZATION, "Basic !!not-base64!!"),
    ] {
        let resp = req.send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(resp.headers()[header::WWW_AUTHENTICATE], "Basic realm=\"gitquarry\"");
        assert_eq!(resp.text().await.unwrap(), "credentials required");
    }
}

#[tokio::test]
async fn basic_credentials_split_at_the_first_colon_so_a_password_may_contain_one() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    create_user(&ctx, "alice", Some("hunter:2")).await;
    create_repo(&ctx, "alice/proj", Visibility::Private).await;
    let base = serve(ctx).await;
    let client = reqwest::Client::new();

    let right = upload_pack_refs(&client, &base, "alice/proj")
        .basic_auth("alice", Some("hunter:2"))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(right, StatusCode::OK);
    let wrong = upload_pack_refs(&client, &base, "alice/proj")
        .basic_auth("alice", Some("hunter"))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(wrong, StatusCode::UNAUTHORIZED);
}

/// Stands in for `gitquarry-federation`'s own
/// `POST /_internal-out/tokens/resolve`: `known_secret` resolves to
/// `("alice", owner_uid, write)` for `repo_uid` only, anything else reports unresolved.
async fn spawn_fake_token_resolver(
    known_secret: &'static str,
    write: bool,
    repo_uid: Uid,
    owner_uid: Option<Uid>,
) -> String {
    type Known = (&'static str, bool, Uid, Option<Uid>);
    #[derive(serde::Deserialize)]
    struct Req {
        secret: String,
        repo_uid: String,
    }
    async fn handler(
        axum::extract::State((known_secret, write, repo_uid, owner_uid)): axum::extract::State<Known>,
        body: Bytes,
    ) -> Response {
        let req: Req = serde_json::from_slice(&body).unwrap();
        let ok = req.secret == known_secret && req.repo_uid == repo_uid.as_str();
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::to_vec(&serde_json::json!({
                "ok": ok,
                "username": ok.then_some("alice"),
                "owner_uid": owner_uid.filter(|_| ok),
                "write": ok.then_some(write),
            }))
            .unwrap(),
        )
            .into_response()
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new()
        .route("/_internal-out/tokens/resolve", axum::routing::post(handler))
        .with_state((known_secret, write, repo_uid, owner_uid));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// A server where alice owns the private `alice/proj` and federation
/// resolves `secret` as a token on it.
async fn serve_with_federation_token(dir: &std::path::Path, secret: &'static str, write: bool) -> String {
    // The resolver needs the repo's uid, which only exists once the repo
    // does, so the context gets its federation link after the fact.
    let mut ctx = gitquarry_test_support::ctx(dir);
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await.uid;
    let repo_uid = create_repo(&ctx, "alice/proj", Visibility::Private).await;
    ctx.federation = Some(FederationLink {
        base_url: spawn_fake_token_resolver(secret, write, repo_uid, Some(alice)).await,
        internal_token: "unused".to_string(),
        http: gitquarry_wire::ipc::loopback_client().unwrap(),
        peer_transport: gitquarry_core::peer_guard::PeerTransport::SecureOnly,
    });
    serve(Arc::new(ctx)).await
}

/// An empty receive-pack request (just a flush-pkt): no ref updates, so it
/// succeeds for anyone allowed to push without changing the repo.
fn empty_push(client: &reqwest::Client, base: &str, secret: &str) -> reqwest::RequestBuilder {
    client
        .post(format!("{base}/alice/proj/git-receive-pack"))
        .basic_auth(secret, None::<&str>)
        .body("0000")
}

#[tokio::test]
async fn a_read_only_federation_token_can_fetch_but_not_push_and_an_unknown_one_is_unauthorized() {
    let dir = tempfile::tempdir().unwrap();
    let base = serve_with_federation_token(dir.path(), "good-secret", false).await;
    let client = reqwest::Client::new();

    let fetch = upload_pack_refs(&client, &base, "alice/proj")
        .basic_auth("good-secret", None::<&str>)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(fetch, StatusCode::OK);

    // Denied even though alice owns the repo outright: `write: false` caps
    // the token at read-only.
    let push = empty_push(&client, &base, "good-secret").send().await.unwrap();
    assert_eq!(push.status(), StatusCode::FORBIDDEN);
    assert_eq!(push.text().await.unwrap(), "no permission");

    // Unresolved, so it falls through to the password path and fails there
    // too (no such user "bad-secret").
    let bad = upload_pack_refs(&client, &base, "alice/proj")
        .basic_auth("bad-secret", None::<&str>)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(bad, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_write_federation_token_can_push() {
    let dir = tempfile::tempdir().unwrap();
    let base = serve_with_federation_token(dir.path(), "rw-secret", true).await;
    let status = empty_push(&reqwest::Client::new(), &base, "rw-secret")
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, StatusCode::OK);
}

/// Its name alone may be another account's since (#1591).
#[tokio::test]
async fn a_federation_token_is_refused_unless_federation_says_its_account_is_the_one_of_that_name() {
    for told in [None, Some(Uid::default()), Some(Uid::new())] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = gitquarry_test_support::ctx(dir.path());
        create_user(&ctx, "alice", None).await;
        let repo_uid = create_repo(&ctx, "alice/proj", Visibility::Private).await;
        let ctx = AppContext {
            federation: Some(FederationLink {
                base_url: spawn_fake_token_resolver("rw-secret", true, repo_uid, told.clone()).await,
                internal_token: "unused".to_string(),
                http: gitquarry_wire::ipc::loopback_client().unwrap(),
                peer_transport: gitquarry_core::peer_guard::PeerTransport::SecureOnly,
            }),
            ..ctx
        };
        let base = serve(Arc::new(ctx)).await;
        let client = reqwest::Client::new();

        let fetch = upload_pack_refs(&client, &base, "alice/proj").basic_auth("rw-secret", None::<&str>);
        assert_eq!(
            fetch.send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED,
            "{told:?}"
        );
        let push = empty_push(&client, &base, "rw-secret").send().await.unwrap();
        assert_eq!(push.status(), StatusCode::UNAUTHORIZED, "{told:?}");
    }
}

/// Git forgets the credentials a 401 refuses, and a token that counts as a wrong
/// password locks its owner out for as long as the penalty lasts.
#[tokio::test]
async fn a_token_federation_cannot_check_is_not_called_a_wrong_one() {
    let failing = axum::Router::new().fallback(|| async { StatusCode::SERVICE_UNAVAILABLE });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let failing_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, failing).await.unwrap() });
    let token = format!("token_{}", "ab".repeat(20));
    let client = reqwest::Client::new();

    for federation_url in [failing_url.as_str(), "http://127.0.0.1:1"] {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = gitquarry_test_support::ctx(dir.path());
        create_user(&ctx, "alice", Some(PASSWORD)).await;
        create_repo(&ctx, "alice/proj", Visibility::Private).await;
        ctx.federation = Some(FederationLink {
            base_url: federation_url.to_string(),
            internal_token: "unused".to_string(),
            http: gitquarry_wire::ipc::loopback_client().unwrap(),
            peer_transport: gitquarry_core::peer_guard::PeerTransport::SecureOnly,
        });
        let ctx = Arc::new(ctx);
        let base = serve(Arc::clone(&ctx)).await;

        for _ in 0..LOGIN_MAX_ATTEMPTS {
            let fetch = upload_pack_refs(&client, &base, "alice/proj").basic_auth(&token, None::<&str>);
            assert_eq!(fetch.send().await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
        }
        let batch = client
            .post(format!("{base}/alice/proj/info/lfs/objects/batch"))
            .basic_auth(&token, None::<&str>)
            .header(header::CONTENT_TYPE, LFS_JSON)
            .body(r#"{"operation":"download","objects":[]}"#);
        assert_eq!(batch.send().await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
        for _ in 0..LOGIN_MAX_ATTEMPTS {
            let fetch = upload_pack_refs(&client, &base, "alice/proj").basic_auth("alice", Some(&token));
            assert_eq!(fetch.send().await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
        }
        for name in [token.as_str(), "alice"] {
            assert_eq!(ctx.login_attempts.penalty(name), Duration::ZERO);
        }

        let password = upload_pack_refs(&client, &base, "alice/proj").basic_auth("alice", Some(PASSWORD));
        assert_eq!(password.send().await.unwrap().status(), StatusCode::OK);
    }
}

/// An expired, revoked or mistyped token used to go on to the password check and
/// count as a wrong password, which refuses the passwords sent from its address.
#[tokio::test]
async fn a_refused_token_is_no_failed_login_and_guessing_one_is_capped_per_address() {
    const GOOD: &str = "token_abababababababababababababababababababab";
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = gitquarry_test_support::ctx(dir.path());
    create_user(&ctx, "alice", Some(PASSWORD)).await;
    let (alice, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    let alice = alice.unwrap().uid;
    let repo_uid = create_repo(&ctx, "alice/proj", Visibility::Private).await;
    ctx.federation = Some(FederationLink {
        base_url: spawn_fake_token_resolver(GOOD, false, repo_uid, Some(alice)).await,
        internal_token: "unused".to_string(),
        http: gitquarry_wire::ipc::loopback_client().unwrap(),
        peer_transport: gitquarry_core::peer_guard::PeerTransport::SecureOnly,
    });
    let ctx = Arc::new(ctx);
    let base = serve(Arc::clone(&ctx)).await;
    let unknown = [format!("token_{}", "0".repeat(40)), format!("gqpat_{}", "0".repeat(40))];

    let guesses = [
        ("127.0.0.21", unknown[0].as_str(), None),
        ("127.0.0.22", unknown[1].as_str(), None),
        ("127.0.0.24", "alice", Some(unknown[0].as_str())),
        ("127.0.0.25", "alice", Some(unknown[1].as_str())),
        // Were it told apart, a stolen token would find its owner by trying names.
        ("127.0.0.26", "bob", Some(GOOD)),
        ("127.0.0.27", "x-access-token", Some(unknown[0].as_str())),
        ("127.0.0.28", "x-access-token", Some(unknown[1].as_str())),
    ];
    for (ip, user, password) in guesses {
        let client = client_from(ip);
        let fetch = async |user: &str, password: Option<&str>| {
            let request = upload_pack_refs(&client, &base, "alice/proj").basic_auth(user, password);
            request.send().await.unwrap().status()
        };
        for _ in 0..TOKEN_MAX_FAILURES_PER_CLIENT {
            assert_eq!(fetch(user, password).await, StatusCode::UNAUTHORIZED);
        }
        assert_eq!(ctx.login_attempts.penalty(user), Duration::ZERO);
        assert_eq!(fetch("alice", Some(PASSWORD)).await, StatusCode::OK);

        // Past the cap no token is looked up, so a right guess looks like a wrong one.
        assert_eq!(fetch(user, password).await, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(fetch(GOOD, None).await, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(fetch("alice", Some(GOOD)).await, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(fetch("x-access-token", Some(GOOD)).await, StatusCode::TOO_MANY_REQUESTS);
    }
    let elsewhere = upload_pack_refs(&client_from("127.0.0.23"), &base, "alice/proj").basic_auth(GOOD, None::<&str>);
    assert_eq!(elsewhere.send().await.unwrap().status(), StatusCode::OK);
}

#[tokio::test]
async fn a_token_is_just_an_unknown_username_without_federation_configured() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    create_user(&ctx, "alice", None).await;
    create_repo(&ctx, "alice/proj", Visibility::Private).await;
    let base = serve(ctx).await;
    let status = upload_pack_refs(&reqwest::Client::new(), &base, "alice/proj")
        .basic_auth("whatever-secret", None::<&str>)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn too_many_wrong_passwords_slow_a_username_down_without_locking_its_owner_out() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    gitquarry_test_support::user(&ctx, "alice", false).await;
    create_repo(&ctx, "alice/proj", Visibility::Private).await;
    let base = serve(Arc::clone(&ctx)).await;
    let client = reqwest::Client::new();

    for _ in 0..LOGIN_MAX_ATTEMPTS {
        let status = upload_pack_refs(&client, &base, "alice/proj")
            .basic_auth("alice", Some("wrong-password"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    assert!(!ctx.login_attempts.penalty("alice").is_zero());

    // Past the cap the account is slowed, never locked: the person who
    // actually knows the password still gets in, so the counter can't be
    // turned into a denial of service against them. The first penalty step
    // is one second.
    let started = Instant::now();
    let status = upload_pack_refs(&client, &base, "alice/proj")
        .basic_auth("alice", Some(PASSWORD))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, StatusCode::OK);
    assert!(started.elapsed() >= Duration::from_secs(1));
}

/// Regression for #384: the guesses of one burst used to all read the same
/// failure count and all reach Argon2, so the penalty capped nothing.
#[tokio::test]
async fn a_burst_of_simultaneous_guesses_is_queued_and_its_overflow_refused_unchecked() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    gitquarry_test_support::user(&ctx, "alice", false).await;
    create_repo(&ctx, "alice/proj", Visibility::Private).await;
    let base = serve(Arc::clone(&ctx)).await;
    let client = reqwest::Client::new();

    let burst = (0..LOGIN_MAX_ATTEMPTS + 6).map(|_| {
        upload_pack_refs(&client, &base, "alice/proj")
            .basic_auth("alice", Some("wrong-password"))
            .send()
    });
    let statuses: Vec<_> = futures::future::join_all(burst)
        .await
        .into_iter()
        .map(|response| response.unwrap().status())
        .collect();
    let checked = statuses.iter().filter(|s| **s == StatusCode::UNAUTHORIZED).count();
    let refused = statuses.iter().filter(|s| **s == StatusCode::TOO_MANY_REQUESTS).count();
    // Five free, then the ones whose queued start still falls within the
    // ten-second ceiling (1s, 3s, 7s); the rest never reach Argon2.
    assert_eq!((checked, refused), (LOGIN_MAX_ATTEMPTS + 3, 3), "{statuses:?}");
}

#[tokio::test]
async fn a_correct_password_clears_the_failure_counter() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    gitquarry_test_support::user(&ctx, "alice", false).await;
    create_repo(&ctx, "alice/proj", Visibility::Private).await;
    let base = serve(Arc::clone(&ctx)).await;
    let client = reqwest::Client::new();
    let attempt = |password: &'static str| {
        upload_pack_refs(&client, &base, "alice/proj")
            .basic_auth("alice", Some(password))
            .send()
    };

    for _ in 0..LOGIN_MAX_ATTEMPTS - 1 {
        assert_eq!(
            attempt("wrong-password").await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(attempt(PASSWORD).await.unwrap().status(), StatusCode::OK);
    // Had the counter survived, this would be failure number
    // LOGIN_MAX_ATTEMPTS and start the penalty.
    assert_eq!(
        attempt("wrong-password").await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(ctx.login_attempts.penalty("alice").is_zero());
}

/// Regression for #385: with two-factor authentication on, the password
/// alone used to clone and push over HTTP.
#[tokio::test]
async fn an_account_with_two_factor_on_is_refused_its_password_and_told_to_use_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    gitquarry_test_support::user(&ctx, "alice", false).await;
    let (user, etag) = gitquarry_core::auth::access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    let mut user = user.unwrap();
    user.totp_enabled = true;
    let _ = gitquarry_core::auth::access::put_user(ctx.backend().as_ref(), &ctx.cipher, &user, etag.as_deref())
        .await
        .unwrap();
    create_repo(&ctx, "alice/proj", Visibility::Private).await;
    let base = serve(ctx).await;

    let response = upload_pack_refs(&reqwest::Client::new(), &base, "alice/proj")
        .basic_auth("alice", Some(PASSWORD))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(response.headers().contains_key(header::WWW_AUTHENTICATE));
    let body = response.text().await.unwrap();
    assert!(body.contains("personal access token"), "{body}");
}

/// Every way to send a token that opens nothing must look alike, or the answer
/// would tell a guesser which part was right.
#[tokio::test]
async fn a_personal_token_is_taken_as_its_owners_password() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    create_user(&ctx, "alice", Some(PASSWORD)).await;
    create_user(&ctx, "bob", Some(PASSWORD)).await;
    let repo = create_repo(&ctx, "alice/proj", Visibility::Private).await;
    // A token needs no password: two-factor authentication doesn't stop it.
    let backend = ctx.backend();
    let (user, etag) = access::get_user(backend.as_ref(), &ctx.cipher, "alice").await.unwrap();
    let mut alice = user.unwrap();
    alice.totp_enabled = true;
    let _ = access::put_user(backend.as_ref(), &ctx.cipher, &alice, etag.as_deref())
        .await
        .unwrap();
    let git_token = async |ceiling: Permission| {
        let scopes = BTreeMap::from([(repo.clone(), ceiling)]);
        let created = pat::create(&ctx, &alice.uid, "git", scopes, Lifetime::Default).await;
        created.unwrap().unwrap().1
    };
    let writer = git_token(Permission::Owner).await;
    let reader = git_token(Permission::Reporter).await;
    let grant = ApiGrant {
        scopes: [ApiScope::RepoAdmin].into(),
        ..ApiGrant::default()
    };
    let scopes = BTreeMap::from([(repo.clone(), Permission::Owner)]);
    let created = pat::create_api(&ctx, &alice.uid, "api", scopes, grant, Lifetime::Default).await;
    let api = created.unwrap().unwrap().1;
    let base = serve(Arc::clone(&ctx)).await;
    let client = reqwest::Client::new();
    let fetch = |user: &str, password: &str| {
        answer(upload_pack_refs(&client, &base, "alice/proj").basic_auth(user, Some(password)))
    };
    let push = async |user: &str, password: &str| {
        let request = client
            .post(format!("{base}/alice/proj/git-receive-pack"))
            .basic_auth(user, Some(password))
            .body("0000");
        request.send().await.unwrap().status()
    };
    let batch = |user: &str, password: &str| {
        let request = client
            .post(format!("{base}/alice/proj/info/lfs/objects/batch"))
            .basic_auth(user, Some(password))
            .header(header::CONTENT_TYPE, LFS_JSON)
            .body(r#"{"operation":"download","objects":[]}"#);
        answer(request)
    };

    // More than the failed logins an account gets for free.
    for _ in 0..LOGIN_MAX_ATTEMPTS + 1 {
        assert_eq!(fetch("alice", &writer).await.0, StatusCode::OK);
    }
    assert_eq!(batch("alice", &writer).await.0, StatusCode::OK);
    assert_eq!(push("alice", &writer).await, StatusCode::OK);
    assert_eq!(fetch("alice", &reader).await.0, StatusCode::OK);
    assert_eq!(push("alice", &reader).await, StatusCode::FORBIDDEN);
    assert_eq!(fetch(&writer, "").await.0, StatusCode::OK);
    assert_eq!(fetch("x-access-token", &writer).await.0, StatusCode::OK);
    assert_eq!(batch("x-access-token", &writer).await.0, StatusCode::OK);
    assert_eq!(push("x-access-token", &writer).await, StatusCode::OK);
    assert_eq!(push("x-access-token", &reader).await, StatusCode::FORBIDDEN);

    let unknown = format!("gqpat_{}", "0".repeat(40));
    let refused = fetch("alice", &unknown).await;
    assert_eq!(refused.0, StatusCode::UNAUTHORIZED);
    let lfs_refused = batch("alice", &unknown).await;
    assert_eq!(lfs_refused.0, StatusCode::UNAUTHORIZED);
    for (user, password) in [
        ("bob", &writer),
        ("Alice", &writer),
        ("nobody", &writer),
        ("", &writer),
        ("alice", &api),
        ("nobody", &unknown),
        ("X-Access-Token", &writer),
        ("x-access-token ", &writer),
        ("x-access-token", &api),
        ("x-access-token", &unknown),
    ] {
        assert_eq!(fetch(user, password).await, refused, "{user}");
        assert_eq!(batch(user, password).await, lfs_refused, "{user}");
    }
    for user in ["alice", "bob", "x-access-token"] {
        assert_eq!(ctx.login_attempts.penalty(user), Duration::ZERO, "{user}");
    }
}

#[tokio::test]
async fn an_account_called_like_the_wildcard_username_gains_and_loses_nothing() {
    const NAME: &str = "x-access-token";
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let mut tokens = Vec::new();
    for (user, repo) in [("alice", "alice/proj"), (NAME, "x-access-token/own")] {
        create_user(&ctx, user, Some(PASSWORD)).await;
        let uid = create_repo(&ctx, repo, Visibility::Private).await;
        let backend = ctx.backend();
        let (owner, _) = access::get_user(backend.as_ref(), &ctx.cipher, user).await.unwrap();
        let scopes = BTreeMap::from([(uid, Permission::Owner)]);
        let created = pat::create(&ctx, &owner.unwrap().uid, "git", scopes, Lifetime::Default).await;
        tokens.push(created.unwrap().unwrap().1);
    }
    let base = serve(Arc::clone(&ctx)).await;
    let client = reqwest::Client::new();
    let fetch = async |repo: &str, password: &str| {
        let request = upload_pack_refs(&client, &base, repo).basic_auth(NAME, Some(password));
        request.send().await.unwrap().status()
    };

    assert_eq!(fetch("x-access-token/own", PASSWORD).await, StatusCode::OK);
    assert_eq!(fetch("x-access-token/own", &tokens[1]).await, StatusCode::OK);
    assert_eq!(fetch("alice/proj", &tokens[0]).await, StatusCode::OK);
    assert_eq!(fetch("alice/proj", PASSWORD).await, StatusCode::NOT_FOUND);
    assert_eq!(fetch("alice/proj", &tokens[1]).await, StatusCode::UNAUTHORIZED);
    assert_eq!(fetch("x-access-token/own", &tokens[0]).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_federation_token_is_taken_as_its_owners_password() {
    const GOOD: &str = "token_abababababababababababababababababababab";
    let dir = tempfile::tempdir().unwrap();
    let base = serve_with_federation_token(dir.path(), GOOD, false).await;
    let client = reqwest::Client::new();
    let fetch = |user: &str, password: &str| {
        answer(upload_pack_refs(&client, &base, "alice/proj").basic_auth(user, Some(password)))
    };

    assert_eq!(fetch("alice", GOOD).await.0, StatusCode::OK);
    assert_eq!(fetch("x-access-token", GOOD).await.0, StatusCode::OK);
    let refused = fetch("alice", &format!("token_{}", "0".repeat(40))).await;
    assert_eq!(refused.0, StatusCode::UNAUTHORIZED);
    assert_eq!(fetch("bob", GOOD).await, refused);
    assert_eq!(fetch("Alice", GOOD).await, refused);
}

/// Sends `GIT_RATE_LIMIT_ANONYMOUS_MAX` anonymous fetches that must all be
/// served, built by `request` from the attempt's index.
async fn spend_anonymous_budget(request: impl Fn(usize) -> reqwest::RequestBuilder) {
    for i in 0..GIT_RATE_LIMIT_ANONYMOUS_MAX {
        assert_eq!(request(i).send().await.unwrap().status(), StatusCode::OK, "attempt {i}");
    }
}

async fn serve_public_repo(dir: &std::path::Path, trust_forwarded_for: bool) -> String {
    let ctx = AppContext {
        trust_forwarded_for,
        ..gitquarry_test_support::ctx(dir)
    };
    create_repo(&ctx, "acme/demo", Visibility::Public).await;
    serve(Arc::new(ctx)).await
}

#[tokio::test]
async fn anonymous_info_refs_gets_rate_limited_past_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let base = serve_public_repo(dir.path(), false).await;
    let client = reqwest::Client::new();
    spend_anonymous_budget(|_| upload_pack_refs(&client, &base, "acme/demo")).await;
    let resp = upload_pack_refs(&client, &base, "acme/demo").send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_push_advertisement_is_not_counted_against_the_clone_rate_limit() {
    let dir = tempfile::tempdir().unwrap();
    let base = serve_public_repo(dir.path(), false).await;
    let client = reqwest::Client::new();
    let push_refs = || client.get(format!("{base}/acme/demo/info/refs?service=git-receive-pack"));
    spend_anonymous_budget(|_| push_refs()).await;
    assert_eq!(push_refs().send().await.unwrap().status(), StatusCode::OK);
    // The fetch budget is still whole.
    spend_anonymous_budget(|_| upload_pack_refs(&client, &base, "acme/demo")).await;
}

#[tokio::test]
async fn the_rate_limit_ignores_a_forwarded_header_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let base = serve_public_repo(dir.path(), false).await;
    let client = reqwest::Client::new();
    // Trusting the header without a proxy that owns it would let any client
    // pick its own bucket, i.e. opt out of the limit entirely.
    let forwarded_as =
        |i: usize| upload_pack_refs(&client, &base, "acme/demo").header("x-forwarded-for", format!("9.9.9.{i}"));
    spend_anonymous_budget(forwarded_as).await;
    let status = forwarded_as(GIT_RATE_LIMIT_ANONYMOUS_MAX)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_trusted_forwarded_header_keys_the_rate_limit_on_its_last_hop() {
    let dir = tempfile::tempdir().unwrap();
    let base = serve_public_repo(dir.path(), true).await;
    let client = reqwest::Client::new();
    let forwarded = |value: String| upload_pack_refs(&client, &base, "acme/demo").header("x-forwarded-for", value);

    // The proxy appends the address it saw; whatever the client prepends
    // varies freely and must not buy it a fresh bucket.
    spend_anonymous_budget(|i| forwarded(format!("10.0.0.{i}, 9.9.9.9"))).await;
    let exhausted = forwarded("10.0.0.250, 9.9.9.9".to_string())
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(exhausted, StatusCode::TOO_MANY_REQUESTS);
    let other_client = forwarded("9.9.9.9, 8.8.8.8".to_string()).send().await.unwrap().status();
    assert_eq!(other_client, StatusCode::OK);
}

#[tokio::test]
async fn without_the_forwarded_header_a_trusting_server_keys_the_rate_limit_on_the_socket() {
    let dir = tempfile::tempdir().unwrap();
    let base = serve_public_repo(dir.path(), true).await;
    // A request that didn't come through the proxy falls back to its own
    // peer address rather than lumping everyone into one empty key.
    let first_peer = client_from("127.0.0.2");
    spend_anonymous_budget(|_| upload_pack_refs(&first_peer, &base, "acme/demo")).await;
    let exhausted = upload_pack_refs(&first_peer, &base, "acme/demo")
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(exhausted, StatusCode::TOO_MANY_REQUESTS);
    let second_peer = client_from("127.0.0.3");
    let status = upload_pack_refs(&second_peer, &base, "acme/demo")
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, StatusCode::OK);
}

/// The real `pre-receive` hook needs the `gitquarry` binary; this stand-in
/// accepts every push and, like the real one, never tells this process
/// what it did.
fn accept_every_push(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let exe = dir.join("accepting-hook");
    std::fs::write(&exe, "#!/bin/sh\ncat >/dev/null\nexit 0\n").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
    exe
}

/// `base` with alice's Basic credentials in it, the way a git remote URL
/// carries them.
fn as_alice(base: &str) -> String {
    base.replace("http://", &format!("http://alice:{}@", PASSWORD.replace(' ', "%20")))
}

#[tokio::test]
async fn a_push_over_http_emits_the_refs_it_moved() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = AppContext {
        exe_path: accept_every_push(dir.path()),
        ..gitquarry_test_support::ctx(dir.path())
    };
    gitquarry_test_support::user(&ctx, "alice", false).await;
    create_repo(&ctx, "alice/proj", Visibility::Private).await;
    let resolved = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    let work = gitquarry_test_support::Work::new().await;
    let first = work.commit(&[("a.txt", "one\n")], "first").await;
    work.push(&resolved, "refs/heads/main").await;

    let (tx, rx) = std::sync::mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    ctx.events.register(Arc::new(move |event| {
        let _ = tx.lock().unwrap().send(event);
    }));
    let base = serve(Arc::new(ctx)).await;
    let second = work.commit(&[("a.txt", "two\n")], "second").await;
    let remote = format!("{}/alice/proj", as_alice(&base));
    gitquarry_test_support::git(work.path(), &["push", "-q", &remote, "main"]).await;

    let event = rx.recv_timeout(Duration::from_secs(10)).expect("no push event");
    let gitquarry_core::events::RepoEvent::Push { refs, pusher, .. } = event else {
        panic!("not a push event: {event:?}");
    };
    assert_eq!(pusher.as_deref(), Some("alice"));
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].refname, "refs/heads/main");
    assert_eq!(refs[0].old.as_deref(), Some(first.as_str()));
    assert_eq!(refs[0].new.as_deref(), Some(second.as_str()));
}

#[tokio::test]
async fn a_clone_over_http_gets_the_whole_history() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    create_repo(&ctx, "acme/demo", Visibility::Public).await;
    let resolved = ctx.resolve_repo("acme/demo").await.unwrap().unwrap();
    let work = gitquarry_test_support::Work::new().await;
    work.commit(&[("a.txt", "one\n")], "first").await;
    let head = work.commit(&[("b.txt", "two\n")], "second").await;
    work.push(&resolved, "refs/heads/main").await;
    let base = serve(Arc::new(ctx)).await;

    let into = tempfile::tempdir().unwrap();
    let url = format!("{base}/acme/demo");
    gitquarry_test_support::git(into.path(), &["clone", "-q", &url, "c"]).await;
    let clone = into.path().join("c");
    assert_eq!(gitquarry_test_support::git(&clone, &["rev-parse", "HEAD"]).await, head);
    assert_eq!(
        gitquarry_test_support::git(&clone, &["rev-list", "--count", "HEAD"]).await,
        "2"
    );
}

/// Re-wraps every response body so it is polled once more after it ends,
/// which body adapters in front of the git layer may do (the web UI's
/// compression layer does).
async fn poll_body_past_its_end(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    use http_body_util::BodyExt;
    let (parts, body) = next.run(req).await.into_parts();
    let frames = futures::stream::unfold(Some(body), |state| async move {
        let mut body = state?;
        match body.frame().await {
            Some(Ok(frame)) => Some((Ok(frame.into_data().unwrap_or_default()), Some(body))),
            Some(Err(e)) => Some((Err(e), None)),
            None => {
                let _ = body.frame().await;
                None
            }
        }
    });
    Response::from_parts(parts, axum::body::Body::from_stream(frames))
}

#[tokio::test]
async fn a_fetch_survives_its_body_being_polled_past_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    create_repo(&ctx, "acme/demo", Visibility::Public).await;
    let resolved = ctx.resolve_repo("acme/demo").await.unwrap().unwrap();
    let work = gitquarry_test_support::Work::new().await;
    let head = work.commit(&[("a.txt", "one\n")], "first").await;
    work.push(&resolved, "refs/heads/main").await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new()
        .fallback(|| async { PASSTHROUGH })
        .layer(axum::middleware::from_fn_with_state(
            ctx,
            gitquarry_core::git::http::middleware,
        ))
        .layer(axum::middleware::from_fn(poll_body_past_its_end));
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });

    let into = tempfile::tempdir().unwrap();
    gitquarry_test_support::git(into.path(), &["init", "-q", "--bare", "m"]).await;
    let mirror = into.path().join("m");
    let url = format!("http://{addr}/acme/demo");
    gitquarry_test_support::git(
        &mirror,
        &["fetch", "-q", "--prune", "--prune-tags", &url, "+refs/*:refs/*"],
    )
    .await;
    assert_eq!(
        gitquarry_test_support::git(&mirror, &["rev-parse", "refs/heads/main"]).await,
        head
    );
}

#[tokio::test]
async fn a_clone_whose_request_git_gzips_still_works() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    create_repo(&ctx, "acme/demo", Visibility::Public).await;
    let resolved = ctx.resolve_repo("acme/demo").await.unwrap().unwrap();
    let work = gitquarry_test_support::Work::new().await;
    // One distinct commit per branch: git sends a `want` line per distinct
    // oid, and past 1 KiB of them it gzips the upload-pack request.
    const BRANCHES: usize = 40;
    for i in 0..BRANCHES {
        work.commit(&[("n.txt", &i.to_string())], &format!("commit {i}")).await;
        gitquarry_test_support::git(work.path(), &["branch", &format!("b{i}")]).await;
    }
    work.push(&resolved, "refs/heads/main").await;
    let base = serve(Arc::new(ctx)).await;

    let into = tempfile::tempdir().unwrap();
    let url = format!("{base}/acme/demo");
    gitquarry_test_support::git(into.path(), &["clone", "-q", "--mirror", &url, "c"]).await;
    let branches = gitquarry_test_support::git(&into.path().join("c"), &["branch", "--list", "b*"]).await;
    assert_eq!(branches.lines().count(), BRANCHES);
}

#[tokio::test]
async fn a_push_still_uploading_does_not_lock_readers_out_of_the_repo() {
    use tokio::io::AsyncWriteExt;

    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    gitquarry_test_support::user(&ctx, "alice", false).await;
    create_repo(&ctx, "alice/proj", Visibility::Private).await;
    let base = serve(Arc::new(ctx)).await;

    // A push that announces a body and then sends only part of it, the
    // way a slow uploader looks from the server.
    let mut slow = tokio::net::TcpStream::connect(base.trim_start_matches("http://"))
        .await
        .unwrap();
    let auth = {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(format!("alice:{PASSWORD}"))
    };
    let head = format!(
        "POST /alice/proj/git-receive-pack HTTP/1.1\r\nHost: x\r\nAuthorization: Basic {auth}\r\n\
         Content-Type: application/x-git-receive-pack-request\r\nContent-Length: 100000\r\n\r\n0000"
    );
    slow.write_all(head.as_bytes()).await.unwrap();

    // The stalled push is held open by `slow` itself, so the only thing a
    // slow machine can change is how long the server takes to reach it. The
    // cap is a hang detector, not a timing claim; the first fetch also gives
    // the server time to accept and start reading the push before the next.
    let client = reqwest::Client::new();
    for _ in 0..3 {
        let fetch = upload_pack_refs(&client, &base, "alice/proj").basic_auth("alice", Some(PASSWORD));
        let status = tokio::time::timeout(Duration::from_secs(120), fetch.send())
            .await
            .expect("the fetch queued behind the stalled push")
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::OK);
    }
    drop(slow);
}

#[tokio::test]
async fn an_unlisted_repo_clones_anonymously_but_refuses_a_push_without_a_grant() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    create_user(&ctx, "bob", Some(PASSWORD)).await;
    create_repo(&ctx, "acme/hidden", Visibility::Unlisted).await;
    let resolved = ctx.resolve_repo("acme/hidden").await.unwrap().unwrap();
    let work = gitquarry_test_support::Work::new().await;
    let head = work.commit(&[("a.txt", "one\n")], "first").await;
    work.push(&resolved, "refs/heads/main").await;
    let base = serve(Arc::new(ctx)).await;

    let into = tempfile::tempdir().unwrap();
    let url = format!("{base}/acme/hidden");
    gitquarry_test_support::git(into.path(), &["clone", "-q", &url, "c"]).await;
    assert_eq!(
        gitquarry_test_support::git(&into.path().join("c"), &["rev-parse", "HEAD"]).await,
        head
    );

    // The advertisement is a read for every tier (see
    // `a_push_advertisement_is_not_counted_against_the_clone_rate_limit`);
    // the push itself is the `POST` after it.
    let client = reqwest::Client::new();
    let push = || client.post(format!("{base}/acme/hidden/git-receive-pack")).body("0000");
    assert_eq!(push().send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let stranger = push().basic_auth("bob", Some(PASSWORD)).send().await.unwrap().status();
    assert_eq!(stranger, StatusCode::FORBIDDEN);
}

/// Status, challenge and body: all a caller can tell two refusals apart by.
async fn answer(request: reqwest::RequestBuilder) -> (StatusCode, Option<String>, String) {
    let resp = request.send().await.unwrap();
    let challenge = resp
        .headers()
        .get(header::WWW_AUTHENTICATE)
        .map(|v| v.to_str().unwrap().to_string());
    (resp.status(), challenge, resp.text().await.unwrap())
}

#[tokio::test]
async fn a_repo_the_caller_cannot_read_answers_like_one_that_does_not_exist() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    create_user(&ctx, "bob", Some(PASSWORD)).await;
    create_repo(&ctx, "acme/secret", Visibility::Private).await;
    create_repo(&ctx, "acme/limited", Visibility::Limited).await;
    let base = serve(Arc::new(ctx)).await;
    let client = reqwest::Client::new();
    let oid = "a".repeat(64);
    let object = format!("info/lfs/objects/{oid}");
    let request = |repo: &str, method: &Method, path: &str| {
        client
            .request(method.clone(), format!("{base}/{repo}/{path}"))
            .header(header::ACCEPT, LFS_JSON)
    };

    for (method, path) in [
        (Method::GET, "info/refs?service=git-upload-pack"),
        (Method::GET, "info/refs?service=git-receive-pack"),
        (Method::POST, "git-upload-pack"),
        (Method::POST, "git-receive-pack"),
        (Method::POST, "info/lfs/objects/batch"),
        (Method::GET, object.as_str()),
        (Method::PUT, object.as_str()),
        (Method::PUT, "info/lfs/objects/not-an-oid"),
        (Method::GET, "info/lfs/locks"),
        (Method::POST, "info/lfs/locks/verify"),
        (Method::POST, "info/lfs/locks/1/unlock"),
    ] {
        let missing = answer(request("acme/missing", &method, path)).await;
        // The challenge is what makes git ask for credentials at all.
        assert_eq!(missing.0, StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_eq!(
            missing.1.as_deref(),
            Some("Basic realm=\"gitquarry\""),
            "{method} {path}"
        );
        let as_bob = |repo: &str| answer(request(repo, &method, path).basic_auth("bob", Some(PASSWORD)));
        let missing_for_bob = as_bob("acme/missing").await;
        assert_eq!(missing_for_bob.0, StatusCode::NOT_FOUND, "{method} {path}");
        for repo in ["acme/secret", "acme/limited"] {
            assert_eq!(
                answer(request(repo, &method, path)).await,
                missing,
                "{method} {repo} {path}"
            );
        }
        assert_eq!(as_bob("acme/secret").await, missing_for_bob, "bob: {method} {path}");
    }
}

/// A page of the browsing UI whose path happens to end like one of git's
/// (a file named `info/refs`) still reaches it, whether or not the
/// path before it is a private repo's name.
#[tokio::test]
async fn a_page_path_that_ends_like_a_git_one_reaches_the_ui() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    create_repo(&ctx, "acme/secret", Visibility::Private).await;
    let base = serve(ctx).await;
    let client = reqwest::Client::new();

    for repo in ["acme/public/blob/main", "acme/secret", "acme/missing"] {
        for path in [
            "info/refs",
            "info/refs?service=git-evil",
            "info/lfs/locks",
            "info/lfs/objects/readme",
        ] {
            let status = answer(client.get(format!("{base}/{repo}/{path}"))).await.0;
            assert_eq!(status, PASSTHROUGH, "{repo}/{path}");
        }
    }
}
