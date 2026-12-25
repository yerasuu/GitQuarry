//! `POST /_api/v1/repos` and `…/forks` from a client that leaves half-way:
//! the repo is finished, and a retry with the same key gets its answer.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use gitquarry_core::api::{self, idempotency};
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::domain::pat::{self, Lifetime};
use gitquarry_core::auth::entities::{ApiGrant, ApiScope, Permission};
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::uid::Uid;
use gitquarry_i18n::Locale;
use gitquarry_test_support::leaving_client::{HeldWrite, Post};
use gitquarry_test_support::{Work, ctx, send, user};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

const BODY: &str = r#"{"name":"copy"}"#;

/// Admin `alice`'s token posts [`BODY`] to `path` (given `team/proj`'s uid)
/// and leaves while a key ending in `suffix` is written.
async fn leave(path: impl FnOnce(&Uid) -> String, suffix: &'static str) {
    let dir = tempfile::tempdir().unwrap();
    let base = ctx(dir.path());
    let held = HeldWrite::over(Arc::clone(&base.backend));
    let ctx = Arc::new(AppContext {
        backend: held.clone(),
        ..base
    });
    user(&ctx, "alice", true).await;
    let source = repo::create(&ctx, "team/proj", None, None, None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let _ = repo::set_permission(&ctx, &source.uid, "alice", Some(Permission::Owner), Locale::En)
        .await
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("README.md", "hello\n")], "c").await;
    work.push(&source, "refs/heads/main").await;
    let (alice, _) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    let grant = ApiGrant {
        scopes: BTreeSet::from([ApiScope::RepoAdmin]),
        paths: BTreeMap::new(),
    };
    let repos = BTreeMap::from([(source.uid.clone(), Permission::Owner)]);
    let (_, secret) = pat::create_api(&ctx, &alice.unwrap().uid, "agent", repos, grant, Lifetime::Default)
        .await
        .unwrap()
        .unwrap();
    let bearer = format!("Bearer {secret}");
    let path = path(&source.uid);
    let app = axum::Router::new()
        .merge(api::router(&ctx))
        .with_state(Arc::clone(&ctx));
    let post = Post {
        path: &path,
        headers: &[("authorization", &bearer), (idempotency::HEADER, "once")],
        body: BODY.to_string(),
    };

    held.leave_during(&ctx, app.clone(), suffix, post).await;

    let made = ctx.resolve_repo("alice/copy").await.unwrap().unwrap();
    assert!(
        made.remote.exists().await.unwrap(),
        "left without a manifest: {:?}",
        ctx.backend.list_prefix(&format!("repos/{}/", made.uid)).await.unwrap()
    );
    let short = Duration::from_secs(5);
    let one = tokio::time::timeout(short, ctx.copy_slots.take("alice")).await;
    let two = tokio::time::timeout(short, ctx.copy_slots.take("alice")).await;
    assert!(
        matches!((&one, &two), (Ok(Ok(_)), Ok(Ok(_)))),
        "the copy kept its slot after its client left"
    );
    drop((one, two));
    let retry = Request::post(&path)
        .header(header::AUTHORIZATION, &bearer)
        .header(idempotency::HEADER, "once")
        .body(Body::from(BODY))
        .unwrap();
    let page = send(&app, retry).await;
    assert_eq!(page.status, StatusCode::CREATED, "{}", page.body);
    assert!(page.headers.contains_key(idempotency::REPLAYED_HEADER));
    assert!(page.body.contains(made.uid.as_str()), "{}", page.body);
}

#[tokio::test]
async fn a_fork_finishes_after_its_client_left() {
    leave(|source| format!("/_api/v1/repos/{source}/forks"), ".idx").await;
}

#[tokio::test]
async fn a_create_finishes_after_its_client_left() {
    leave(|_| "/_api/v1/repos".to_string(), "/refs.json").await;
}
