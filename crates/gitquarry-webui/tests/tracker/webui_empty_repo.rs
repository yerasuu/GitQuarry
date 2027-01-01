#![cfg(feature = "tracker")]
//! Issues, the board and milestones of a repo nothing has been pushed to.

use axum::Router;
use axum::http::StatusCode;
use gitquarry_core::auth::entities::Permission;
use gitquarry_core::domain::repo;
use gitquarry_core::storage::entities::Visibility;
use gitquarry_i18n::Locale;
use gitquarry_test_support::{Session, TrackerFixture, tracker_fixture};
use std::sync::Arc;

const NOTHING_PUSHED: &str = "Empty repo: nothing pushed yet.";

async fn empty_repo(name: &str, visibility: Visibility) -> (TrackerFixture, Router) {
    let f = tracker_fixture(&[]).await;
    let created = repo::create(&f.ctx, name, None, None, None, visibility)
        .await
        .unwrap()
        .unwrap();
    gitquarry_test_support::user(&f.ctx, "dev", false).await;
    let _ = repo::set_permission(&f.ctx, &created.uid, "dev", Some(Permission::Developer), Locale::En)
        .await
        .unwrap();
    let app = gitquarry_webui::webui::router(Arc::clone(&f.ctx));
    (f, app)
}

#[tokio::test]
async fn its_issues_milestones_and_board_are_readable() {
    let (_f, app) = empty_repo("team/empty", Visibility::Public).await;
    let dev = Session::login(&app, "dev").await;
    for (route, fields) in [
        (
            "/_issues",
            &[("title", "first task"), ("column", "0"), ("column_name", "To do")][..],
        ),
        ("/_milestones", &[("title", "first milestone")][..]),
    ] {
        let mut all = vec![("repo", "team/empty")];
        all.extend_from_slice(fields);
        let page = dev.post(&app, route, &all).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{route}: {}", page.body);
    }
    for (query, shows) in [
        ("view=issues", "first task"),
        ("view=issue&number=1", "first task"),
        ("view=new_issue", r#"action="/_issues""#),
        ("view=milestones", "first milestone"),
        ("view=milestone&number=1", "first milestone"),
        ("view=board", "first task"),
    ] {
        let path = format!("/team/empty?{query}");
        let anonymous = Session::get_as(&app, &path, None).await;
        for page in [dev.get(&app, &path).await, anonymous] {
            assert_eq!(page.status, StatusCode::OK, "{query}: {}", page.body);
            assert!(!page.body.contains(NOTHING_PUSHED), "{query}: {}", page.body);
            // The form to file an issue is only for whoever is logged in.
            if query != "view=new_issue" {
                assert!(page.body.contains(shows), "{query}: {}", page.body);
            }
        }
        if query == "view=new_issue" {
            let page = dev.get(&app, &path).await;
            assert!(page.body.contains(shows), "{query}: {}", page.body);
        }
    }
    for query in ["view=issue&number=9", "view=milestone&number=9"] {
        let page = dev.get(&app, &format!("/team/empty?{query}")).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{query}: {}", page.body);
    }
    for query in ["", "?view=about", "?view=tree", "?view=log"] {
        let page = dev.get(&app, &format!("/team/empty{query}")).await;
        assert!(page.body.contains(NOTHING_PUSHED), "{query}: {}", page.body);
    }
}

#[tokio::test]
async fn a_private_one_stays_hidden() {
    let (_f, app) = empty_repo("team/secret", Visibility::Private).await;
    for query in ["view=issues", "view=issue&number=1", "view=milestones", "view=board"] {
        let page = Session::get_as(&app, &format!("/team/secret?{query}"), None).await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{query}: {}", page.body);
    }
}
