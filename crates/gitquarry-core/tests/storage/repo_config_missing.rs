//! A repo whose `config.json` is gone from the bucket. Nothing says any more
//! whether it was private, archived, protected or deleted, so every path has
//! to answer as if there were no repo, and none may store a default config
//! in its place.

use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::domain::merge_request::{self, NewMergeRequest, Rejection, RejectionKind};
use gitquarry_core::domain::repo::{self, ConfPatch};
use gitquarry_core::internal_api;
use gitquarry_core::migrations::{self, Mode};
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_core::storage::merge_requests::MergeStrategy;
use gitquarry_core::storage::settings;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{PASSWORD, Work, git};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

const REPO: &str = "alice/proj";

/// `alice/proj`, private and with one commit, owned by a user who logs in.
async fn private_repo(dir: &Path) -> (Arc<AppContext>, ResolvedRepo) {
    let ctx = Arc::new(gitquarry_test_support::ctx(dir));
    gitquarry_test_support::user(&ctx, "alice", false).await;
    let (alice, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    let owner = OwnerRef::User(alice.unwrap().uid);
    let resolved = repo::create(&ctx, REPO, None, Some(owner), None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("secret.txt", "s3cr3t\n")], "first").await;
    work.push(&resolved, "refs/heads/main").await;
    (ctx, resolved)
}

fn config_key(resolved: &ResolvedRepo) -> String {
    format!("repos/{}/.conf/config.json", resolved.uid)
}

async fn lose_config(ctx: &AppContext, resolved: &ResolvedRepo) {
    let _ = ctx.backend().delete(&config_key(resolved)).await.unwrap();
    assert!(!has_config(ctx, resolved).await);
}

async fn has_config(ctx: &AppContext, resolved: &ResolvedRepo) -> bool {
    ctx.backend().get(&config_key(resolved)).await.unwrap().1.is_some()
}

async fn serve(ctx: Arc<AppContext>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().layer(axum::middleware::from_fn_with_state(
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

#[tokio::test]
async fn git_and_lfs_over_http_answer_as_if_there_were_no_repo() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, resolved) = private_repo(dir.path()).await;
    let base = serve(Arc::clone(&ctx)).await;
    let client = reqwest::Client::new();
    let ask = |repo: &str, path: &str, login: bool| {
        let url = format!("{base}/{repo}/{path}");
        let request = if path.starts_with("info/refs") {
            client.get(url)
        } else {
            let json = "application/vnd.git-lfs+json";
            client
                .post(url)
                .header(header::ACCEPT, json)
                .header(header::CONTENT_TYPE, json)
                .body(r#"{"operation":"download","objects":[]}"#)
        };
        let request = if login {
            request.basic_auth("alice", Some(PASSWORD))
        } else {
            request
        };
        async move {
            let response = request.send().await.unwrap();
            (response.status(), response.text().await.unwrap())
        }
    };
    let paths = [
        "info/refs?service=git-upload-pack",
        "info/refs?service=git-receive-pack",
        "info/lfs/objects/batch",
    ];
    for path in paths {
        assert_eq!(ask(REPO, path, false).await.0, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(ask(REPO, path, true).await.0, StatusCode::OK, "{path}");
    }

    lose_config(&ctx, &resolved).await;
    for path in paths {
        for login in [false, true] {
            let answer = ask(REPO, path, login).await;
            assert_eq!(answer, ask("alice/nope", path, login).await, "{path} login={login}");
            assert!(answer.0.is_client_error(), "{path} login={login}: {answer:?}");
        }
    }
}

#[tokio::test]
async fn a_settings_save_fails_instead_of_storing_a_default_config() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, resolved) = private_repo(dir.path()).await;
    lose_config(&ctx, &resolved).await;

    let patch = ConfPatch {
        description: Some("new".to_string()),
        owner: None,
        visibility: Visibility::Public,
        archived: false,
        is_template: false,
    };
    assert!(repo::set_conf(&ctx, &resolved, patch).await.is_err());
    assert!(repo::set_topics(&ctx, &resolved, "rust").await.is_err());
    assert!(repo::delete(&ctx, &resolved, REPO).await.is_err());
    let (alice, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, "alice")
        .await
        .unwrap();
    let alice = OwnerRef::User(alice.unwrap().uid);
    let fork = repo::fork(&ctx, &resolved, "alice/copy", None, alice, "alice", Locale::En).await;
    assert!(fork.is_err());
    assert!(!has_config(&ctx, &resolved).await);
}

/// These run after a push, an upload or a click and drop their own errors.
#[tokio::test]
async fn bookkeeping_writes_never_store_a_default_config() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, resolved) = private_repo(dir.path()).await;
    lose_config(&ctx, &resolved).await;

    let backend = ctx.backend();
    settings::bump_pack_bytes(backend.as_ref(), &ctx.cipher, &resolved.uid, 10).await;
    settings::bump_lfs_bytes(backend.as_ref(), &ctx.cipher, &resolved.uid, 10).await;
    settings::touch_last_push(backend.as_ref(), &ctx.cipher, &resolved.uid, 1, "main").await;
    repo::toggle_star(&ctx, "alice", &resolved.uid).await.unwrap();
    repo::toggle_watch(&ctx, "alice", &resolved.uid).await.unwrap();
    assert!(!has_config(&ctx, &resolved).await);
}

#[tokio::test]
async fn the_internal_api_answers_404() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, resolved) = private_repo(dir.path()).await;
    let ask = || async {
        let name = Query(HashMap::from([("name".to_string(), REPO.to_string())]));
        let repo = Query(HashMap::from([("repo".to_string(), REPO.to_string())]));
        [
            internal_api::handler_uid_for_name(State(Arc::clone(&ctx)), name)
                .await
                .status(),
            internal_api::handler_mr_list(State(Arc::clone(&ctx)), repo)
                .await
                .status(),
        ]
    };
    assert_eq!(ask().await, [StatusCode::OK; 2]);
    lose_config(&ctx, &resolved).await;
    assert_eq!(ask().await, [StatusCode::NOT_FOUND; 2]);
}

/// The server runs the migrations before it listens, so one broken repo
/// failing them would keep every other one offline.
#[tokio::test]
async fn the_startup_migrations_step_over_it() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, resolved) = private_repo(dir.path()).await;
    lose_config(&ctx, &resolved).await;

    migrations::reader_floor::run(&ctx.backend(), &ctx.cipher, Mode::Apply)
        .await
        .unwrap();
    assert!(!has_config(&ctx, &resolved).await);
}

/// The merge request lives on the target, which still has its config, and
/// must not hand out or land what the fork holds.
#[tokio::test]
async fn a_merge_request_from_a_fork_that_lost_it_shows_nothing_and_cannot_be_merged() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = gitquarry_test_support::ctx(dir.path());
    let alice = gitquarry_test_support::account(&ctx, "alice", None).await;
    let owner = OwnerRef::User(alice.uid);
    let target = repo::create(&ctx, REPO, None, Some(owner.clone()), None, Visibility::Public)
        .await
        .unwrap()
        .unwrap();
    let work = Work::new().await;
    work.commit(&[("a.txt", "a\n")], "first").await;
    work.push(&target, "refs/heads/main").await;
    let fork = repo::fork(&ctx, &target, "alice/copy", None, owner, "alice", Locale::En)
        .await
        .unwrap()
        .unwrap();
    git(work.path(), &["checkout", "-q", "-b", "feature"]).await;
    work.commit(&[("secret.txt", "s3cr3t\n")], "from the fork").await;
    work.push(&fork, "refs/heads/main").await;
    let new = NewMergeRequest {
        source_repo: &fork.uid,
        source_branch: "feature",
        target_branch: "main",
        title: "t",
        description: "d",
        author: "alice",
    };
    let mr = merge_request::create(&ctx, &target, new, Locale::En).await.unwrap();

    let head = merge_request::source_head(&ctx, &target, &mr).await.unwrap();
    assert!(head.is_some());
    let preview = merge_request::preview_merge(&ctx, &target, mr.number, &MergeStrategy::Merge, Locale::En).await;
    assert!(preview.is_ok(), "mergeable while the fork has its config");

    lose_config(&ctx, &fork).await;
    let head = merge_request::source_head(&ctx, &target, &mr).await.unwrap();
    assert_eq!(head, None);
    {
        let mirror = ctx.open_mirror_read(&target).await.unwrap();
        let shown = merge_request::diff(&ctx, &target, &mirror.path, &mr, u64::MAX)
            .await
            .unwrap();
        assert_eq!((shown.diff.as_str(), shown.commits.len()), ("", 0));
        assert_eq!(shown.head_sha, None);
        let fast_forwardable = merge_request::fast_forwardable(&ctx, &target, &mirror.path, &mr).await;
        assert!(!fast_forwardable.unwrap());
        // The page asks for these too, and must not fail over a lost fork.
        let conflicts = merge_request::conflicts(&ctx, &target, &mirror.path, &mr).await;
        assert_eq!(conflicts.unwrap(), None);
    }

    let (before, _etag) = target.remote.get_manifest().await.unwrap();
    let merged = merge_request::merge(&ctx, &target, mr.number, "alice", MergeStrategy::Merge, Locale::En).await;
    let refused = merged.err().expect("the merge is refused");
    assert_eq!(
        Rejection::of(&refused).map(Rejection::kind),
        Some(RejectionKind::Blocked),
        "{refused:#}"
    );
    let (after, _etag) = target.remote.get_manifest().await.unwrap();
    assert_eq!(after.refs, before.refs);
}
