//! A git token over a group, over git-smart-HTTP and LFS: every repo there and in
//! its subgroups, whenever it came, as long as it is there and the token's owner
//! is in the group.

use axum::http::{StatusCode, header};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::domain::pat::{self, Lifetime, Selection};
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::storage::uid::Uid;
use gitquarry_test_support::account;
use gitquarry_test_support::namespaces::{group_of, move_repo, owned_repo, set_role};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

async fn serve(ctx: Arc<AppContext>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new()
        .fallback(|| async { StatusCode::IM_A_TEAPOT })
        .layer(axum::middleware::from_fn_with_state(
            ctx,
            gitquarry_core::git::http::middleware,
        ));
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });
    base
}

async fn token(ctx: &AppContext, owner: &Uid, place: &Uid, ceiling: Permission) -> String {
    let selection = Selection {
        namespaces: BTreeMap::from([(place.clone(), ceiling)]),
        ..Selection::default()
    };
    let made = pat::create_over(ctx, owner, "laptop", selection, None, Lifetime::Default).await;
    made.unwrap().unwrap().1
}

/// What a clone, a push, an LFS download and an LFS upload are answered.
async fn answers(base: &str, name: &str, secret: &str) -> [StatusCode; 4] {
    let client = reqwest::Client::new();
    let send = async |request: reqwest::RequestBuilder| {
        let request = request.basic_auth("bob", Some(secret));
        request.send().await.unwrap().status()
    };
    let batch = |operation: &str| {
        client
            .post(format!("{base}/{name}/info/lfs/objects/batch"))
            .header(header::CONTENT_TYPE, "application/vnd.git-lfs+json")
            .body(format!(r#"{{"operation":"{operation}","objects":[]}}"#))
    };
    [
        send(client.get(format!("{base}/{name}/info/refs?service=git-upload-pack"))).await,
        send(client.post(format!("{base}/{name}/git-receive-pack")).body("0000")).await,
        send(batch("download")).await,
        send(batch("upload")).await,
    ]
}

const ALL: [StatusCode; 4] = [StatusCode::OK; 4];
const NONE: [StatusCode; 4] = [StatusCode::UNAUTHORIZED; 4];
const READS: [StatusCode; 4] = [
    StatusCode::OK,
    StatusCode::FORBIDDEN,
    StatusCode::OK,
    StatusCode::FORBIDDEN,
];

#[tokio::test]
async fn a_git_token_over_a_group_follows_its_repos_and_its_owner() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(gitquarry_test_support::ctx(dir.path()));
    let alice = account(&ctx, "alice", None).await.uid;
    let bob = account(&ctx, "bob", None).await.uid;
    let team = group_of(&ctx, &alice, "team", None).await;
    set_role(&ctx, &team, "bob", Some("developer")).await;
    let writer = token(&ctx, &bob, &team.uid, Permission::Owner).await;
    let reader = token(&ctx, &bob, &team.uid, Permission::Reporter).await;
    let own = token(&ctx, &bob, &bob, Permission::Owner).await;
    group_of(&ctx, &alice, "web", Some(&team)).await;
    let app = owned_repo(&ctx, "team/app").await;
    owned_repo(&ctx, "team/web/nested").await;
    owned_repo(&ctx, "bob/own").await;
    let base = serve(Arc::clone(&ctx)).await;

    for name in ["team/app", "team/web/nested"] {
        assert_eq!(answers(&base, name, &writer).await, ALL, "{name}");
        assert_eq!(answers(&base, name, &reader).await, READS, "{name}");
        assert_eq!(answers(&base, name, &own).await, NONE, "{name}");
    }
    assert_eq!(answers(&base, "bob/own", &own).await, ALL);
    assert_eq!(answers(&base, "bob/own", &writer).await, NONE);

    move_repo(&ctx, &app, "team/app", "alice/app").await;
    assert_eq!(answers(&base, "alice/app", &writer).await, NONE);
    set_role(&ctx, &team, "bob", None).await;
    assert_eq!(answers(&base, "team/web/nested", &writer).await, NONE);
}
