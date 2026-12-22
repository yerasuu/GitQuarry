//! A soft-deleted repo on the web: gone for everyone, its owner included, as
//! it is over git and the API, except for the admin who may still restore it.

use axum::http::StatusCode;
use gitquarry_core::app::{AppContext, ResolvedRepo};
use gitquarry_core::auth::access;
use gitquarry_core::domain::{merge_request, repo};
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, Work, ctx};
use std::sync::Arc;

struct Instance {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    app: axum::Router,
    repo: ResolvedRepo,
}

impl Instance {
    /// `alice/proj`, public, with the open merge request 1, and an admin `root`.
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(ctx(dir.path()));
        gitquarry_test_support::user(&ctx, "alice", false).await;
        gitquarry_test_support::user(&ctx, "root", true).await;
        let repo = repo::create(
            &ctx,
            "alice/proj",
            None,
            Some(owner(&ctx, "alice").await),
            Some("a described repo".to_string()),
            Visibility::Public,
        )
        .await
        .unwrap()
        .unwrap();
        let work = Work::new().await;
        work.commit(&[("README.md", "# Readme of the repo\n")], "first").await;
        gitquarry_test_support::git(work.path(), &["switch", "-q", "-c", "feature"]).await;
        work.commit(&[("key.txt", "new\n")], "second").await;
        work.push(&repo, "refs/heads/main").await;
        let new = merge_request::NewMergeRequest {
            source_repo: &repo.uid,
            source_branch: "feature",
            target_branch: "main",
            title: "Rotate the signing key",
            description: "",
            author: "alice",
        };
        merge_request::create(&ctx, &repo, new, Locale::En).await.unwrap();
        let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
        Self {
            _dir: dir,
            ctx,
            app,
            repo,
        }
    }

    async fn delete(&self) {
        repo::delete(&self.ctx, &self.repo, "alice/proj").await.unwrap();
    }
}

async fn owner(ctx: &AppContext, username: &str) -> OwnerRef {
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    OwnerRef::User(user.unwrap().uid)
}

#[tokio::test]
async fn a_deleted_public_repo_answers_404_on_every_read() {
    let gq = Instance::new().await;
    let paths = [
        "/alice/proj",
        "/alice/proj?view=tree",
        "/alice/proj?view=log",
        "/alice/proj?view=merges",
        "/alice/proj?view=merge&number=1",
        "/alice/proj/blob/main/README.md",
        "/_raw/plain/alice/proj?path=README.md",
        "/_raw/plain/alice/proj/refs/heads/main/README.md",
        "/_raw/snapshot/alice/proj",
        "/_raw/atom/alice/proj",
    ];
    for path in paths {
        let page = Session::get_as(&gq.app, path, None).await;
        assert_eq!(page.status, StatusCode::OK, "GET {path}: {}", page.body);
    }

    gq.delete().await;
    let alice = Session::login(&gq.app, "alice").await;
    for cookie in [None, Some(alice.cookie.as_str())] {
        for path in paths {
            let page = Session::get_as(&gq.app, path, cookie).await;
            assert_eq!(page.status, StatusCode::NOT_FOUND, "GET {path}: {}", page.body);
        }
    }
    // A login redirect would tell it from a repo that was never there.
    let settings = Session::get_as(&gq.app, "/alice/proj?view=settings", None).await;
    assert_eq!(settings.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_admin_still_reaches_a_deleted_repo_to_restore_it() {
    let gq = Instance::new().await;
    gq.delete().await;
    let root = Session::login(&gq.app, "root").await;
    for path in ["/alice/proj", "/alice/proj?view=settings_danger_zone"] {
        let page = root.get(&gq.app, path).await;
        assert_eq!(page.status, StatusCode::OK, "GET {path}: {}", page.body);
    }
}

#[tokio::test]
async fn no_listing_names_a_deleted_repo() {
    let gq = Instance::new().await;
    let alice = Session::login(&gq.app, "alice").await;
    let starred = alice
        .post(
            &gq.app,
            "/_account/favorites",
            &[("star_action", "toggle_star"), ("repo", "alice/proj")],
        )
        .await;
    assert!(starred.status.is_success(), "{}", starred.body);
    let (mut user, etag) = access::get_user(gq.ctx.backend().as_ref(), &gq.ctx.cipher, "alice")
        .await
        .map(|(user, etag)| (user.unwrap(), etag))
        .unwrap();
    user.favorites_public = true;
    access::put_user(gq.ctx.backend().as_ref(), &gq.ctx.cipher, &user, etag.as_deref())
        .await
        .unwrap();

    // The index caches its candidates, so reading it first is what leaves the
    // repo named there after the deletion.
    let paths = ["/", "/_profile/alice", "/_profile/alice/favorites"];
    for path in paths {
        let page = Session::get_as(&gq.app, path, None).await;
        assert!(page.body.contains("alice/proj"), "GET {path}: {}", page.body);
    }
    gq.delete().await;
    for path in paths {
        let page = Session::get_as(&gq.app, path, None).await;
        assert_eq!(page.status, StatusCode::OK, "GET {path}");
        assert!(!page.body.contains("alice/proj"), "GET {path}: {}", page.body);
    }
    let own = alice.get(&gq.app, "/_repos").await;
    assert_eq!(own.status, StatusCode::OK);
    assert!(!own.body.contains("alice/proj"), "{}", own.body);
}

#[tokio::test]
async fn a_fork_stops_naming_its_deleted_source() {
    let gq = Instance::new().await;
    let root = owner(&gq.ctx, "root").await;
    repo::fork(&gq.ctx, &gq.repo, "root/copy", None, root, Locale::En)
        .await
        .unwrap()
        .unwrap();
    let page = Session::get_as(&gq.app, "/root/copy", None).await;
    assert!(page.body.contains("alice/proj"), "{}", page.body);

    gq.delete().await;
    let page = Session::get_as(&gq.app, "/root/copy", None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains("alice/proj"), "{}", page.body);
}
