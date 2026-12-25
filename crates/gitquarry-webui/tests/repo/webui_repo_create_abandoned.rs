//! `POST /_fork/<repo>` and `POST /_new` from a browser that leaves half-way:
//! the repo is finished and audited, never left as objects with no repo.

use gitquarry_core::app::AppContext;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_core::storage::{audit, settings};
use gitquarry_test_support::leaving_client::{HeldWrite, Post};
use gitquarry_test_support::{Session, Work, ctx, user};
use std::sync::Arc;
use std::time::Duration;

/// Admin `alice` posts `fields` to `path` and leaves while a key ending in
/// `suffix` is written; `alice/copy` must be there all the same, with the
/// commit of the template `team/proj` if `copied`, and audited as `action`.
async fn leave(path: &str, fields: &[(&str, &str)], suffix: &'static str, copied: bool, action: &str) {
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
    let work = Work::new().await;
    let sha = work.commit(&[("README.md", "hello\n")], "c").await;
    work.push(&source, "refs/heads/main").await;
    let (mut config, etag) = source.remote.get_repo_config().await.unwrap();
    config.is_template = true;
    let backend = ctx.backend();
    let _ = settings::put_repo_config(
        backend.as_ref(),
        source.uid.as_str(),
        &config,
        etag.as_deref(),
        &ctx.cipher,
    )
    .await
    .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
    let alice = Session::login(&app, "alice").await;
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("csrf", &alice.csrf)
        .extend_pairs(fields)
        .finish();
    let post = Post {
        path,
        headers: &[
            ("cookie", &alice.cookie),
            ("content-type", "application/x-www-form-urlencoded"),
        ],
        body,
    };

    held.leave_during(&ctx, app, suffix, post).await;

    let made = ctx.resolve_repo("alice/copy").await.unwrap().unwrap();
    assert!(
        made.remote.exists().await.unwrap(),
        "left without a manifest: {:?}",
        backend.list_prefix(&format!("repos/{}/", made.uid)).await.unwrap()
    );
    let short = Duration::from_secs(5);
    let one = tokio::time::timeout(short, ctx.copy_slots.take("alice")).await;
    let two = tokio::time::timeout(short, ctx.copy_slots.take("alice")).await;
    assert!(
        matches!((&one, &two), (Ok(Ok(_)), Ok(Ok(_)))),
        "the copy kept its slot after its client left"
    );
    drop((one, two));
    let (manifest, _) = made.remote.get_manifest().await.unwrap();
    assert_eq!(manifest.refs.get("refs/heads/main"), copied.then_some(&sha));
    let audited = audit::list_recent_for(&backend, &ctx.cipher, "alice/copy")
        .await
        .unwrap();
    assert!(audited.iter().any(|e| e.action == action && e.actor == "alice"));
}

#[tokio::test]
async fn a_fork_finishes_after_its_browser_left() {
    let fields = [("namespace", "alice"), ("name", "copy")];
    leave("/_fork/team/proj", &fields, ".idx", true, "repo.fork").await;
}

#[tokio::test]
async fn a_repo_from_a_template_finishes_after_its_browser_left() {
    let fields = [("namespace", "alice"), ("name", "copy"), ("template", "team/proj")];
    leave("/_new", &fields, ".idx", true, "repo.create").await;
}

#[tokio::test]
async fn an_empty_repo_finishes_after_its_browser_left() {
    let fields = [("namespace", "alice"), ("name", "copy")];
    leave("/_new", &fields, "/refs.json", false, "repo.create").await;
}
