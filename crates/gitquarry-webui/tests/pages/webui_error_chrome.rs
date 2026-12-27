//! The error pages under the viewer's own header, and what they say for an
//! archived repo, without telling a private repo from a missing one.

use axum::http::StatusCode;
use gitquarry_core::app::AppContext;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Page, Session, ctx};
use std::sync::Arc;

struct World {
    _dir: tempfile::TempDir,
    app: axum::Router,
}

/// Private `team/secret` and archived `team/old`, on which `dev` is a developer
/// and `eve` has nothing.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let ctx: Arc<AppContext> = Arc::new(ctx(dir.path()));
    for name in ["dev", "eve"] {
        gitquarry_test_support::user(&ctx, name, false).await;
    }
    for (name, archived) in [("team/secret", false), ("team/old", true)] {
        let resolved = repo::create(&ctx, name, None, None, None, Visibility::Private)
            .await
            .unwrap()
            .unwrap();
        let _ = repo::set_permission(&ctx, &resolved.uid, "dev", Some(Permission::Developer), Locale::En)
            .await
            .unwrap();
        gitquarry_test_support::set_archived(&ctx, &resolved, archived).await;
    }
    let app = gitquarry_webui::webui::router(ctx);
    World { _dir: dir, app }
}

fn signed_in(page: &Page) -> bool {
    page.body.contains(r#"href="/_account/security""#)
}

#[tokio::test]
async fn an_error_page_has_the_header_of_whoever_is_asking() {
    let w = world().await;
    let eve = Session::login(&w.app, "eve").await;
    let page = eve.get(&w.app, "/team/secret").await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
    assert!(signed_in(&page), "{}", page.body);

    let page = Session::get_as(&w.app, "/team/secret", None).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
    assert!(!signed_in(&page), "{}", page.body);
    assert!(page.body.contains(r#"href="/_login""#), "{}", page.body);
}

#[tokio::test]
async fn a_private_repo_answers_like_one_that_is_not_there() {
    let w = world().await;
    let eve = Session::login(&w.app, "eve").await;
    for view in ["", "?view=settings", "?view=board"] {
        let hidden = eve.get(&w.app, &format!("/team/secret{view}")).await;
        let absent = eve.get(&w.app, &format!("/team/absent{view}")).await;
        assert_eq!(hidden.status, StatusCode::NOT_FOUND, "{view}");
        assert_eq!(absent.status, StatusCode::NOT_FOUND, "{view}");
        assert_eq!(hidden.body.replace("secret", "absent"), absent.body, "{view}");
    }
}

#[tokio::test]
async fn an_archived_repo_is_not_reported_as_a_lack_of_access() {
    let w = world().await;
    let dev = Session::login(&w.app, "dev").await;
    let page = dev
        .post(&w.app, "/_tags/create/team/old", &[("tag", "v1"), ("source", "main")])
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert!(page.body.contains("This repository is archived"), "{}", page.body);
    assert!(!page.body.contains("have access to this"), "{}", page.body);
    assert!(signed_in(&page), "{}", page.body);
    assert!(!page.body.contains(r#"class="btn secondary""#), "{}", page.body);
}

#[tokio::test]
async fn a_developer_is_told_their_permission_is_short_not_that_they_are_no_admin() {
    let w = world().await;
    let dev = Session::login(&w.app, "dev").await;
    let page = dev.get(&w.app, "/team/secret?view=settings").await;
    assert_eq!(page.status, StatusCode::FORBIDDEN, "{}", page.body);
    assert!(
        page.body.contains("your permission on this repo isn&#39;t enough")
            || page.body.contains("your permission on this repo isn't enough"),
        "{}",
        page.body
    );
    assert!(!page.body.contains("an admin"), "{}", page.body);
}
