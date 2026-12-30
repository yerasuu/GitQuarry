//! A real `git push` over smart-HTTP into a server whose backend is the one
//! `gitquarry.toml` builds (cache included), with the real `gitquarry
//! pre-receive-hook` writing the bucket from its own process — the only
//! setup where this process's cached `refs.json` and the bucket's disagree.

mod abandoned_push;
mod abandoned_ssh_push;
mod late_body;
mod lost_while_storing;
mod mirror_push;
mod refreshed_cache;
mod refused_refs;
mod repacked_meanwhile;

use gitquarry_core::app::AppContext;
use gitquarry_core::config::Config;
use gitquarry_core::crypto::bootstrap;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_test_support::{PASSWORD, Work, git};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

const PASSPHRASE: &str = "hunter2";

async fn server_ctx(root: &Path) -> AppContext {
    server_ctx_on(root, "files").await
}

async fn server_ctx_on(root: &Path, engine: &str) -> AppContext {
    let bucket = root.join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let config_path = root.join("gitquarry.toml");
    gitquarry_test_support::private_file::write_private(
        &config_path,
        format!(
            "[buckets.main]\ndriver = \"local\"\nengine = {engine:?}\nbucket = {:?}\npassphrase = {PASSPHRASE:?}\n",
            bucket.to_string_lossy()
        ),
    )
    .unwrap();
    let config = Config::load_from(&config_path).unwrap();
    let backend = gitquarry_core::storage::build_backend(config.bucket("main").unwrap())
        .unwrap()
        .backend;
    let cipher = Arc::new(
        bootstrap::get_or_create_cipher(backend.as_ref(), PASSPHRASE)
            .await
            .unwrap(),
    );
    AppContext {
        bucket: "main".to_string(),
        config_path,
        exe_path: env!("CARGO_BIN_EXE_gitquarry").into(),
        backend,
        cipher,
        ..gitquarry_test_support::ctx(root)
    }
}

fn app(ctx: Arc<AppContext>) -> axum::Router {
    axum::Router::new()
        .fallback(|| async { axum::http::StatusCode::NOT_FOUND })
        .layer(axum::middleware::from_fn_with_state(
            ctx,
            gitquarry_core::git::http::middleware,
        ))
}

async fn serve(ctx: Arc<AppContext>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app(ctx).into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });
    format!("http://alice:{}@{addr}", PASSWORD.replace(' ', "%20"))
}

/// A repo made the way `/_new` makes one, owned by alice, and its HTTP URL.
async fn new_repo(root: &Path) -> (Arc<AppContext>, String) {
    new_repo_in(server_ctx(root).await).await
}

async fn new_repo_in(ctx: AppContext) -> (Arc<AppContext>, String) {
    gitquarry_test_support::user(&ctx, "alice", false).await;
    let owner = gitquarry_core::domain::repo::resolve_owner_ref(&ctx, "alice")
        .await
        .unwrap();
    gitquarry_core::domain::repo::create(&ctx, "alice/proj", None, owner, None, Visibility::Private)
        .await
        .unwrap()
        .unwrap();
    let ctx = Arc::new(ctx);
    let base = serve(Arc::clone(&ctx)).await;
    (ctx, format!("{base}/alice/proj"))
}

#[tokio::test]
async fn the_only_branch_pushed_into_a_new_repo_is_its_head_whatever_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url) = new_repo(dir.path()).await;
    let work = Work::new().await;
    work.commit(&[("a.txt", "one\n")], "first").await;
    git(work.path(), &["branch", "-q", "-m", "trunk"]).await;

    git(work.path(), &["push", "-q", &url, "trunk"]).await;

    let resolved = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    let mirror = ctx.open_mirror_read(&resolved).await.unwrap();
    assert_eq!(
        gitquarry_core::git::browse::resolve_head(&mirror.path)
            .await
            .unwrap()
            .as_deref(),
        Some("refs/heads/trunk")
    );
}

/// A repo with `trunk` (HEAD) and `side` pushed, and a work tree holding both.
async fn repo_with_trunk_and_side(dir: &Path) -> (Arc<AppContext>, String, Work) {
    let (ctx, url) = new_repo(dir).await;
    let work = push_trunk_and_side(&url).await;
    (ctx, url, work)
}

async fn push_trunk_and_side(url: &str) -> Work {
    let work = Work::new().await;
    work.commit(&[("a.txt", "one\n")], "first").await;
    git(work.path(), &["branch", "-q", "-m", "trunk"]).await;
    git(work.path(), &["push", "-q", url, "trunk"]).await;
    git(work.path(), &["branch", "-q", "side", "trunk"]).await;
    git(work.path(), &["push", "-q", url, "side"]).await;
    work
}

/// Read off the mirror a fresh sync builds from the bucket's manifest.
async fn branches_in_bucket(ctx: &AppContext) -> (Option<String>, Vec<String>) {
    let resolved = ctx.resolve_repo("alice/proj").await.unwrap().unwrap();
    let mirror = ctx.open_mirror_read(&resolved).await.unwrap();
    let head = gitquarry_core::git::browse::resolve_head(&mirror.path).await.unwrap();
    let refs = git(&mirror.path, &["for-each-ref", "--format=%(refname)", "refs/heads"]).await;
    (head, refs.lines().map(str::to_owned).collect())
}

#[tokio::test]
async fn a_push_deleting_the_head_branch_is_rejected_and_the_bucket_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;

    let out = tokio::process::Command::new("git")
        .current_dir(work.path())
        .args(["push", "-q", &url, ":trunk"])
        .output()
        .await
        .unwrap();

    assert!(!out.status.success());
    let (head, refs) = branches_in_bucket(&ctx).await;
    assert_eq!(head.as_deref(), Some("refs/heads/trunk"));
    assert_eq!(refs, ["refs/heads/side", "refs/heads/trunk"]);
}

#[tokio::test]
async fn a_push_deleting_a_branch_other_than_head_still_works() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;

    git(work.path(), &["push", "-q", &url, ":side"]).await;

    let (head, refs) = branches_in_bucket(&ctx).await;
    assert_eq!(head.as_deref(), Some("refs/heads/trunk"));
    assert_eq!(refs, ["refs/heads/trunk"]);
}

fn assert_clean_remote_output(stderr: &str, root: &Path) {
    assert!(!stderr.contains('\x1b'), "ANSI codes reached the client:\n{stderr}");
    assert!(
        !stderr.contains(root.to_str().unwrap()),
        "a server path reached the client:\n{stderr}"
    );
    for noise in ["WARN", "INFO", "ERROR", "s3db::"] {
        assert!(!stderr.contains(noise), "tracing output reached the client:\n{stderr}");
    }
}

#[tokio::test]
async fn a_rejected_push_shows_its_reason_to_the_client_without_colour_or_server_paths() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, url, work) = repo_with_trunk_and_side(dir.path()).await;

    let out = tokio::process::Command::new("git")
        .current_dir(work.path())
        .args(["push", &url, ":trunk"])
        .output()
        .await
        .unwrap();

    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("remote: push rejected: it deletes the branch HEAD points to"),
        "reason missing:\n{stderr}"
    );
    assert_clean_remote_output(&stderr, dir.path());
}

#[tokio::test]
async fn an_accepted_push_shows_no_tracing_output_to_the_client() {
    let dir = tempfile::tempdir().unwrap();
    let (_ctx, url) = new_repo(dir.path()).await;
    let work = Work::new().await;
    work.commit(&[("a.txt", "one\n")], "first").await;
    git(work.path(), &["branch", "-q", "-m", "trunk"]).await;

    let out = tokio::process::Command::new("git")
        .current_dir(work.path())
        .args(["push", &url, "trunk"])
        .output()
        .await
        .unwrap();

    assert!(out.status.success());
    assert_clean_remote_output(&String::from_utf8_lossy(&out.stderr), dir.path());
}

/// `redb` is the engine the setup wizard writes for a local bucket: one
/// database file, which the hook of each push opens while the server holds it.
#[tokio::test]
async fn pushes_at_once_into_a_redb_bucket_the_server_holds_open_all_land() {
    const PUSHES: usize = 4;
    let dir = tempfile::tempdir().unwrap();
    let (ctx, url) = new_repo_in(server_ctx_on(dir.path(), "redb").await).await;
    let work = push_trunk_and_side(&url).await;
    let mut pushes = Vec::new();
    for n in 0..PUSHES {
        let branch = format!("at-once-{n}");
        git(work.path(), &["branch", "-q", &branch, "trunk"]).await;
        pushes.push(
            tokio::process::Command::new("git")
                .current_dir(work.path())
                .args(["push", &url, &branch])
                .output(),
        );
    }

    for push in futures::future::join_all(pushes).await {
        let push = push.unwrap();
        assert!(
            push.status.success(),
            "push failed:\n{}",
            String::from_utf8_lossy(&push.stderr)
        );
    }

    let (_, refs) = branches_in_bucket(&ctx).await;
    assert_eq!(refs.len(), PUSHES + 2, "{refs:?}");
}
