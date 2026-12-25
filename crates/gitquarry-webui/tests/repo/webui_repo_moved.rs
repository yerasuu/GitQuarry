//! Pages under the name a repo had before a move: whoever can see the repo is
//! redirected to it, and nobody else learns that it moved.

use axum::http::StatusCode;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::access;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::{OwnerRef, Visibility};
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, ctx};
use std::sync::Arc;

const OLD: &str = "alice/proj";
const NEW: &str = "bob/moved";

struct Instance {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    app: axum::Router,
}

impl Instance {
    /// alice's `visibility` [`OLD`], moved to bob's [`NEW`]. `rita` holds a
    /// grant on it, `eve` none.
    async fn with_moved_repo(visibility: Visibility) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(ctx(dir.path()));
        for name in ["alice", "bob", "rita", "eve"] {
            gitquarry_test_support::user(&ctx, name, false).await;
        }
        let created = repo::create(&ctx, OLD, None, Some(owner(&ctx, "alice").await), None, visibility)
            .await
            .unwrap()
            .unwrap();
        let _ = repo::set_permission(&ctx, &created.uid, "rita", Some(Permission::Reporter), Locale::En)
            .await
            .unwrap();
        repo::rename(&ctx, &created, OLD, NEW, owner(&ctx, "bob").await, None, Locale::En)
            .await
            .unwrap()
            .unwrap();
        let app = gitquarry_webui::webui::router(Arc::clone(&ctx));
        Self { _dir: dir, ctx, app }
    }

    async fn get(&self, path: &str, session: Option<&Session>) -> Page {
        Session::get_as(&self.app, path, session.map(|s| s.cookie.as_str())).await
    }
}

async fn owner(ctx: &AppContext, username: &str) -> OwnerRef {
    let (user, _etag) = access::get_user(ctx.backend().as_ref(), &ctx.cipher, username)
        .await
        .unwrap();
    OwnerRef::User(user.unwrap().uid)
}

fn redirect(page: &Page) -> (StatusCode, Option<&str>) {
    let location = (page.status != StatusCode::NOT_FOUND).then(|| page.location());
    (page.status, location)
}

#[tokio::test]
async fn the_former_name_of_a_public_repo_redirects_its_pages() {
    let gq = Instance::with_moved_repo(Visibility::Public).await;

    for (asked, sent_to) in [
        ("/alice/proj", "/bob/moved"),
        ("/alice/proj?view=log&ref=main", "/bob/moved?view=log&ref=main"),
        ("/alice/proj/blob/main/src/lib.rs", "/bob/moved/blob/main/src/lib.rs"),
    ] {
        let page = gq.get(asked, None).await;
        assert_eq!(
            redirect(&page),
            (StatusCode::MOVED_PERMANENTLY, Some(sent_to)),
            "{asked}"
        );
    }
    let landed = gq.get("/bob/moved", None).await;
    assert_eq!(landed.status, StatusCode::OK);
}

#[tokio::test]
async fn the_former_name_of_a_private_repo_redirects_only_who_can_see_it() {
    let gq = Instance::with_moved_repo(Visibility::Private).await;
    let rita = Session::login(&gq.app, "rita").await;
    // alice owned the repo under the former name, and bob's namespace isn't hers.
    let alice = Session::login(&gq.app, "alice").await;
    let eve = Session::login(&gq.app, "eve").await;

    let page = gq.get("/alice/proj?view=log", Some(&rita)).await;
    assert_eq!(
        redirect(&page),
        (StatusCode::MOVED_PERMANENTLY, Some("/bob/moved?view=log"))
    );

    for (who, session) in [("nobody", None), ("alice", Some(&alice)), ("eve", Some(&eve))] {
        for path in ["", "?view=log", "/blob/main/README.md"] {
            let moved = gq.get(&format!("/alice/proj{path}"), session).await;
            let never = gq.get(&format!("/alice/nope{path}"), session).await;
            assert_eq!(moved.status, never.status, "{who} {path}");
            assert_eq!(moved.status, StatusCode::NOT_FOUND, "{who} {path}");
            assert!(!moved.body.contains("bob/moved"), "{who} {path}: {}", moved.body);
        }
    }
}

/// Its address is what opens an unlisted repo, so the former one must not
/// hand out the new one.
#[tokio::test]
async fn the_former_name_of_an_unlisted_repo_redirects_only_who_holds_a_grant() {
    let gq = Instance::with_moved_repo(Visibility::Unlisted).await;
    let rita = Session::login(&gq.app, "rita").await;
    let eve = Session::login(&gq.app, "eve").await;

    assert_eq!(gq.get("/bob/moved", None).await.status, StatusCode::OK);
    assert_eq!(gq.get("/alice/proj", None).await.status, StatusCode::NOT_FOUND);
    assert_eq!(gq.get("/alice/proj", Some(&eve)).await.status, StatusCode::NOT_FOUND);

    let page = gq.get("/alice/proj", Some(&rita)).await;
    assert_eq!(redirect(&page), (StatusCode::MOVED_PERMANENTLY, Some("/bob/moved")));
}

#[tokio::test]
async fn a_new_repo_under_the_former_name_shows_its_own_page() {
    let gq = Instance::with_moved_repo(Visibility::Public).await;
    repo::create(
        &gq.ctx,
        OLD,
        None,
        Some(owner(&gq.ctx, "alice").await),
        Some("the successor".to_string()),
        Visibility::Public,
    )
    .await
    .unwrap()
    .unwrap();

    let page = gq.get("/alice/proj", None).await;

    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("the successor"), "{}", page.body);
}

/// Each `/_raw/` kind under `repo`, with a query to keep where it takes one.
fn raw_paths(repo: &str) -> [String; 7] {
    let sha = "a".repeat(40);
    [
        format!("/_raw/plain/{repo}?ref=main&path=src/a%20b.rs"),
        format!("/_raw/plain/{repo}/refs/heads/release/v1/src/lib.rs"),
        format!("/_raw/patch/{repo}?sha={sha}"),
        format!("/_raw/rawdiff/{repo}?sha={sha}"),
        format!("/_raw/snapshot/{repo}?ref=v1.0&fmt=zip"),
        format!("/_raw/atom/{repo}"),
        format!("/_raw/release_asset/{repo}?tag=v1.0&filename=a.tar.gz"),
    ]
}

#[tokio::test]
async fn raw_files_and_feeds_redirect_from_the_former_name_of_a_public_repo() {
    let gq = Instance::with_moved_repo(Visibility::Public).await;

    for (asked, sent_to) in raw_paths(OLD).iter().zip(raw_paths(NEW)) {
        let page = gq.get(asked, None).await;
        assert_eq!(
            redirect(&page),
            (StatusCode::MOVED_PERMANENTLY, Some(sent_to.as_str())),
            "{asked}"
        );
    }
}

#[tokio::test]
async fn raw_files_and_feeds_of_a_hidden_repo_redirect_only_who_holds_a_grant() {
    for visibility in [Visibility::Private, Visibility::Unlisted] {
        let gq = Instance::with_moved_repo(visibility).await;
        let rita = Session::login(&gq.app, "rita").await;
        let alice = Session::login(&gq.app, "alice").await;
        let eve = Session::login(&gq.app, "eve").await;

        for (asked, sent_to) in raw_paths(OLD).iter().zip(raw_paths(NEW)) {
            let page = gq.get(asked, Some(&rita)).await;
            assert_eq!(
                redirect(&page),
                (StatusCode::MOVED_PERMANENTLY, Some(sent_to.as_str())),
                "{visibility:?} {asked}"
            );
        }
        for (who, session) in [("nobody", None), ("alice", Some(&alice)), ("eve", Some(&eve))] {
            for (old, never) in raw_paths(OLD).iter().zip(raw_paths("alice/nope")) {
                let moved = gq.get(old, session).await;
                let never = gq.get(&never, session).await;
                assert_eq!(moved.status, StatusCode::NOT_FOUND, "{visibility:?} {who} {old}");
                assert_eq!(moved.status, never.status, "{visibility:?} {who} {old}");
                assert_eq!(moved.headers, never.headers, "{visibility:?} {who} {old}");
                // The refusal repeats the name that was asked for.
                assert_eq!(
                    moved.body,
                    never.body.replace("alice/nope", OLD),
                    "{visibility:?} {who} {old}"
                );
            }
        }
    }
}

/// A browser may keep following a 301 it has stored after another repo takes
/// the former name.
#[tokio::test]
async fn a_redirect_from_the_former_name_is_not_to_be_stored() {
    let gq = Instance::with_moved_repo(Visibility::Public).await;

    for asked in ["/alice/proj", "/_raw/atom/alice/proj"] {
        let page = gq.get(asked, None).await;
        assert_eq!(page.status, StatusCode::MOVED_PERMANENTLY, "{asked}");
        assert_eq!(page.headers["cache-control"], "no-store", "{asked}");
    }
}
