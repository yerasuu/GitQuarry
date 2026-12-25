//! A private repo whose `config.json` is gone from the bucket: the web says
//! what it says of a repo that was never there, to everyone, instead of
//! showing it as the public one a default config describes.

use axum::http::StatusCode;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_test_support::{Session, Work, ctx};
use std::sync::Arc;

const PATHS: [&str; 9] = [
    "/alice/proj",
    "/alice/proj?view=tree",
    "/alice/proj?view=log",
    "/alice/proj?view=merges",
    "/alice/proj/blob/main/README.md",
    "/_raw/plain/alice/proj?path=README.md",
    "/_raw/plain/alice/proj/refs/heads/main/README.md",
    "/_raw/snapshot/alice/proj",
    "/_raw/atom/alice/proj",
];

async fn owner(ctx: &AppContext, username: &str) -> OwnerRef {
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    OwnerRef::User(user.unwrap().uid)
}

#[tokio::test]
async fn a_repo_that_lost_its_config_is_not_found_and_not_listed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Arc::new(ctx(dir.path()));
    gitquarry_test_support::user(&ctx, "alice", false).await;
    gitquarry_test_support::user(&ctx, "root", true).await;
    let resolved = repo::create(
        &ctx,
        "alice/proj",
        None,
        Some(owner(&ctx, "alice").await),
        None,
        Visibility::Private,
    )
    .await
    .unwrap()
    .unwrap();
    let work = Work::new().await;
    work.commit(&[("README.md", "# Readme of the repo\n")], "first").await;
    work.push(&resolved, "refs/heads/main").await;
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let alice = Session::login(&app, "alice").await;
    let root = Session::login(&app, "root").await;
    for path in PATHS {
        let page = Session::get_as(&app, path, None).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "GET {path}");
        let page = alice.get(&app, path).await;
        assert_eq!(page.status, StatusCode::OK, "GET {path}: {}", page.body);
    }

    let config = format!("repos/{}/.conf/config.json", resolved.uid);
    let _ = ctx.backend().delete(&config).await.unwrap();
    for cookie in [None, Some(alice.cookie.as_str()), Some(root.cookie.as_str())] {
        for path in PATHS.into_iter().chain(["/alice/proj?view=settings"]) {
            let page = Session::get_as(&app, path, cookie).await;
            assert_eq!(page.status, StatusCode::NOT_FOUND, "GET {path}: {}", page.body);
            assert!(!page.body.contains("config.json"), "GET {path}: {}", page.body);
        }
        for path in ["/", "/_profile/alice"] {
            let page = Session::get_as(&app, path, cookie).await;
            assert_eq!(page.status, StatusCode::OK, "GET {path}");
            assert!(!page.body.contains("alice/proj"), "GET {path}: {}", page.body);
        }
    }

    // A save from a page opened before the loss.
    let saved = alice
        .post(
            &app,
            "/alice/proj?view=settings",
            &[("action", "set_topics"), ("topics", "rust")],
        )
        .await;
    assert!(!saved.status.is_success(), "{}", saved.body);
    assert!(ctx.backend().get(&config).await.unwrap().1.is_none());
}
