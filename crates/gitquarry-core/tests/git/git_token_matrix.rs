//! What a personal access token does over every git-smart-HTTP and LFS
//! endpoint: a git token up to its ceiling on the repo, an API one nothing,
//! whatever its scopes.

use axum::http::{Method, StatusCode, header};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

const OBJECT: &str = "info/lfs/objects/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// Each endpoint with the ceiling it takes. A push's advertisement is read
/// before anything says the push will be sent.
const ENDPOINTS: [(Method, &str, &str, Permission); 13] = [
    (
        Method::GET,
        "info/refs?service=git-upload-pack",
        "",
        Permission::Reporter,
    ),
    (
        Method::GET,
        "info/refs?service=git-receive-pack",
        "",
        Permission::Reporter,
    ),
    (Method::POST, "git-upload-pack", "0000", Permission::Reporter),
    (Method::POST, "git-receive-pack", "0000", Permission::Developer),
    (
        Method::POST,
        "info/lfs/objects/batch",
        r#"{"operation":"download","objects":[]}"#,
        Permission::Reporter,
    ),
    (
        Method::POST,
        "info/lfs/objects/batch",
        r#"{"operation":"upload","objects":[]}"#,
        Permission::Developer,
    ),
    (Method::GET, OBJECT, "", Permission::Reporter),
    (Method::PUT, OBJECT, "not it", Permission::Developer),
    (Method::GET, "info/lfs/locks", "", Permission::Reporter),
    (
        Method::POST,
        "info/lfs/locks",
        r#"{"path":"a.bin"}"#,
        Permission::Developer,
    ),
    (Method::POST, "info/lfs/locks/verify", "{}", Permission::Reporter),
    (Method::POST, "info/lfs/locks/1/unlock", "{}", Permission::Developer),
    (
        Method::POST,
        "info/lfs/locks/1/unlock",
        r#"{"force":true}"#,
        Permission::Developer,
    ),
];

struct Server {
    ctx: Arc<AppContext>,
    _dir: tempfile::TempDir,
    base: String,
    alice: Uid,
    repo: Uid,
}

impl Server {
    /// `alice`'s private `alice/proj` behind the git middleware alone.
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
        let alice = gitquarry_test_support::account(&ctx, "alice", None).await.uid;
        let repo = gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, None, None, Visibility::Private)
            .await
            .unwrap()
            .unwrap()
            .uid;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/alice/proj", listener.local_addr().unwrap());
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
            ctx,
            _dir: dir,
            base,
            alice,
            repo,
        }
    }

    fn repos(&self, ceiling: Permission) -> BTreeMap<Uid, Permission> {
        BTreeMap::from([(self.repo.clone(), ceiling)])
    }

    /// From an address of its own, since refused tokens count against theirs.
    async fn answers(&self, secret: &str, address: [u8; 4]) -> Vec<StatusCode> {
        let client = reqwest::Client::builder()
            .local_address(IpAddr::from(address))
            .build()
            .unwrap();
        let mut answers = Vec::with_capacity(ENDPOINTS.len());
        for (method, path, body, _) in ENDPOINTS {
            let request = client
                .request(method, format!("{}/{path}", self.base))
                .basic_auth("alice", Some(secret))
                .header(header::CONTENT_TYPE, "application/vnd.git-lfs+json")
                .body(body);
            answers.push(request.send().await.unwrap().status());
        }
        answers
    }
}

#[tokio::test]
async fn a_git_token_reaches_each_endpoint_up_to_its_ceiling() {
    let server = Server::start().await;
    for (n, ceiling) in [
        Permission::Guest,
        Permission::Reporter,
        Permission::Developer,
        Permission::Maintainer,
        Permission::Owner,
    ]
    .into_iter()
    .enumerate()
    {
        let (token, secret) = pat::create(
            &server.ctx,
            &server.alice,
            "laptop",
            server.repos(ceiling.max(Permission::Reporter)),
            Lifetime::Default,
        )
        .await
        .unwrap()
        .unwrap();
        if ceiling == Permission::Guest {
            let backend = server.ctx.backend();
            gitquarry_test_support::stored_as_guest(backend.as_ref(), &server.ctx.cipher, &token.uid, &server.repo)
                .await;
        }
        let answers = server.answers(&secret, [127, 0, 1, n as u8 + 1]).await;
        for ((method, path, _, needed), status) in ENDPOINTS.into_iter().zip(answers) {
            let said = format!("{ceiling:?} {method} {path}: {status}");
            match ceiling {
                Permission::Guest => assert_eq!(status, StatusCode::NOT_FOUND, "{said}"),
                _ if ceiling < needed => assert_eq!(status, StatusCode::FORBIDDEN, "{said}"),
                _ => assert!(
                    ![StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN, StatusCode::IM_A_TEAPOT].contains(&status),
                    "{said}"
                ),
            }
        }
    }
}

#[tokio::test]
async fn an_api_token_reaches_no_git_endpoint_whatever_its_scope() {
    let server = Server::start().await;
    for (n, scope) in ApiScope::ALL.into_iter().enumerate() {
        let grant = ApiGrant {
            scopes: [scope].into(),
            ..ApiGrant::default()
        };
        let repos = server.repos(Permission::Owner);
        let (_, secret) = gitquarry_test_support::token_made_as_admin(
            &server.ctx,
            &server.alice,
            "agent",
            repos,
            grant,
            Lifetime::Default,
        )
        .await
        .unwrap()
        .unwrap();
        let answers = server.answers(&secret, [127, 0, 2, n as u8 + 1]).await;
        assert!(
            answers.iter().all(|&status| status == StatusCode::UNAUTHORIZED),
            "{scope:?}: {answers:?}"
        );
    }
}
