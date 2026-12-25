//! A fork's page and a cross-fork merge request name the other repo only to a
//! viewer who could find that repo listed.

use axum::http::StatusCode;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::{merge_request, repo};
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, Work, ctx};
use std::sync::Arc;

struct Instance {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    app: axum::Router,
    source: ResolvedRepo,
    fork: ResolvedRepo,
}

async fn owner(ctx: &AppContext, username: &str) -> OwnerRef {
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    OwnerRef::User(user.unwrap().uid)
}

impl Instance {
    /// Public `alice/upstream` and its fork `bob/fork`, whose branch
    /// `feature` is merge request 1 on `alice/upstream`. `carol` has no
    /// grant on either.
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(ctx(dir.path()));
        for name in ["alice", "bob", "carol"] {
            gitquarry_test_support::user(&ctx, name, false).await;
        }
        let alice = owner(&ctx, "alice").await;
        let source = repo::create(&ctx, "alice/upstream", None, Some(alice), None, Visibility::Public)
            .await
            .unwrap()
            .unwrap();
        let work = Work::new().await;
        work.commit(&[("README.md", "hello\n")], "first").await;
        gitquarry_test_support::git(work.path(), &["switch", "-q", "-c", "feature"]).await;
        work.commit(&[("new.txt", "new\n")], "second").await;
        work.push(&source, "refs/heads/main").await;
        let bob = owner(&ctx, "bob").await;
        let fork = repo::fork(&ctx, &source, "bob/fork", None, bob, "bob", Locale::En)
            .await
            .unwrap()
            .unwrap();
        let new = merge_request::NewMergeRequest {
            source_repo: &fork.uid,
            source_branch: "feature",
            target_branch: "main",
            title: "Add a file",
            description: "",
            author: "bob",
        };
        merge_request::create(&ctx, &source, new, Locale::En).await.unwrap();
        let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
        Self {
            _dir: dir,
            ctx,
            app,
            source,
            fork,
        }
    }

    async fn set_visibility(&self, repo: &ResolvedRepo, visibility: Visibility) {
        let (config, _etag) = repo.remote.get_repo_config().await.unwrap();
        let patch = repo::ConfPatch {
            description: config.description,
            owner: config.owner,
            visibility,
            archived: false,
            is_template: false,
        };
        let _ = repo::set_conf(&self.ctx, repo, patch).await.unwrap();
    }

    /// Whether `path` contains `name` for nobody, for `carol` and for `bob`.
    async fn named(&self, path: &str, name: &str) -> [bool; 3] {
        let carol = Session::login(&self.app, "carol").await;
        let bob = Session::login(&self.app, "bob").await;
        let mut named = [false; 3];
        let viewers = [None, Some(carol.cookie.as_str()), Some(bob.cookie.as_str())];
        for (seen, cookie) in named.iter_mut().zip(viewers) {
            let page = Session::get_as(&self.app, path, cookie).await;
            assert_eq!(page.status, StatusCode::OK, "{}", page.body);
            *seen = page.body.contains(name);
        }
        named
    }
}

#[tokio::test]
async fn a_fork_names_its_source_only_to_who_may_see_it_listed() {
    let gq = Instance::new().await;
    let _ = repo::set_permission(&gq.ctx, &gq.source.uid, "bob", Some(Permission::Reporter), Locale::En)
        .await
        .unwrap();
    for (visibility, expected) in [
        (Visibility::Public, [true, true, true]),
        (Visibility::Limited, [false, true, true]),
        (Visibility::Unlisted, [false, false, true]),
        (Visibility::Private, [false, false, true]),
    ] {
        gq.set_visibility(&gq.source, visibility).await;
        assert_eq!(
            gq.named("/bob/fork", "alice/upstream").await,
            expected,
            "{visibility:?}"
        );
    }
}

#[tokio::test]
async fn a_merge_request_names_its_source_fork_only_to_who_may_see_it_listed() {
    let gq = Instance::new().await;
    let path = "/alice/upstream?view=merge&number=1";
    for (visibility, expected) in [
        (Visibility::Public, [true, true, true]),
        (Visibility::Private, [false, false, true]),
    ] {
        gq.set_visibility(&gq.fork, visibility).await;
        assert_eq!(gq.named(path, "bob/fork").await, expected, "{visibility:?}");
    }
}

#[tokio::test]
async fn a_merge_request_outlives_the_config_of_its_source_fork() {
    let gq = Instance::new().await;
    let config = format!("repos/{}/.conf/config.json", gq.fork.uid);
    let _ = gq.ctx.backend().delete(&config).await.unwrap();
    let path = "/alice/upstream?view=merge&number=1";
    assert_eq!(gq.named(path, "bob/fork").await, [false, false, false]);
}
